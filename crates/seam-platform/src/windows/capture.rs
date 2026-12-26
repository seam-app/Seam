//! Low-level Windows input capture (`WH_MOUSE_LL` + `WH_KEYBOARD_LL`) on a dedicated
//! `THREAD_PRIORITY_TIME_CRITICAL` thread with zero mutexes in the hook hot path.
//!
//! # v0.2 Architecture
//! - **Raw Input (`RIDEV_INPUTSINK`)**: a hidden unshown top-level tool window owned by the
//!   capture thread receives `WM_INPUT` for mice (`0x01/0x02`) and Precision Touchpads
//!   (`0x0D/0x05`) so wheel events emit [`CapturedEvent::Scroll`] with accurate
//!   [`seam_proto::PointerDevice`] classification and synthesized trackpad phases
//!   (`Began` → `Changed` → `Ended` after 80 ms idle).
//! - **Fast-flick exact deltas**: grab mode parks the cursor at the center of the **largest**
//!   display and hides it behind the process-bound 64×64 [`CursorShield`] layered window
//!   **without** `ClipCursor` confinement. Because `WH_MOUSE_LL` suppresses (`LRESULT(1)`) every
//!   `WM_MOUSEMOVE`, the physical cursor stays at `park_pt` with zero `SetCursorPos` syscalls on
//!   the hot path and full half-display physical pixel headroom (e.g. ±960×±540 on 1080p,
//!   ±1920×±1080 on 4K) per packet — avoiding `ClipCursor` clamping and preventing stalled hooks
//!   from ever trapping the user in a 1×1 clip rect.
//! - **Long-lived forward mode**: the hidden top-level capture window listens for
//!   `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, `WM_POWERBROADCAST`, and `WM_WTSSESSION_CHANGE`
//!   (sleep/wake, lock/unlock, fast user switching), while the 500 ms watchdog detects UAC secure
//!   desktop switches (`OpenInputDesktop`), cursor drift, Z-order theft, and `LowLevelHooksTimeout`
//!   hook removal, automatically reinstalling hooks and re-asserting park/shield state.

use std::cell::{Cell, RefCell};
use std::mem::size_of;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Once};
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, Result};
use seam_proto::keymap::{hid, win_scancode_to_hid, WinScancode};
use seam_proto::Button;
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use crate::{EnvironmentSink, InputBlock};
use windows::Win32::System::Power::{
    RegisterPowerSettingNotification, UnregisterPowerSettingNotification, SetThreadExecutionState,
    ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, HPOWERNOTIFY, POWERBROADCAST_SETTING,
};
use windows::Win32::System::SystemServices::GUID_SESSION_DISPLAY_STATUS;
use windows::Win32::UI::WindowsAndMessaging::{DEVICE_NOTIFY_WINDOW_HANDLE, PBT_POWERSETTINGCHANGE};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetLastInputInfo, MapVirtualKeyW, LASTINPUTINFO, MAPVK_VK_TO_VSC_EX,
    VK_CONTROL, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetMessageTime, GetMessageW, KillTimer, PeekMessageW, PostThreadMessageW, RegisterClassW,
    SetCursorPos, SetTimer, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HC_ACTION,
    HHOOK, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, MSG, MSLLHOOKSTRUCT, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, PM_NOREMOVE, WH_KEYBOARD_LL, WH_MOUSE_LL, WM_APP,
    WM_DISPLAYCHANGE, WM_DPICHANGED, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_POWERBROADCAST,
    WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_TIMER,
    WM_WTSSESSION_CHANGE, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP, WTS_CONSOLE_CONNECT, WTS_CONSOLE_DISCONNECT, WTS_REMOTE_CONNECT,
    WTS_REMOTE_DISCONNECT, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK, XBUTTON1, XBUTTON2,
};

use super::cursor::{self, CursorShield, CursorShieldHandle};
use super::displays::{DisplayCache, DisplaySnapshot};
use super::raw_input::{
    is_input_desktop_default, read_raw_input, register_raw_input, unregister_raw_input,
    DesktopSwitchTracker, ParsedRawInput, RawInputTracker, ScrollTimerAction,
    TrackpadScrollSynthesizer,
};
use crate::warp::{sample_from_before_move, HAND_HINT_MS};
use crate::{Capture, CapturedEvent, SyntheticInput, SEAM_MAGIC};

const WM_SEAM_SET_GRAB: u32 = WM_APP + 1;
const WM_SEAM_STOP: u32 = WM_APP + 2;
/// Refresh display cache and re-assert park point / cursor shield if grabbed (e.g. display change).
const WM_SEAM_REASSERT_GRAB: u32 = WM_APP + 3;
/// Pause shield and clear transient key/scroll state on sleep, session lock, or fast user switch.
const WM_SEAM_SESSION_SUSPEND: u32 = WM_APP + 4;
/// Full recovery after wake, session unlock, fast user switch return, or UAC secure desktop exit.
const WM_SEAM_RECOVER_ENV: u32 = WM_APP + 5;

const CAPTURE_WINDOW_CLASS: PCWSTR = w!("SeamCaptureHiddenWindow");
static REGISTER_CAPTURE_CLASS: Once = Once::new();

/// Window timer IDs on the hidden capture window.
const SCROLL_END_TIMER_ID: usize = 1;
const RECOVERY_REASSERT_TIMER_ID: usize = 2;

const RECOVERY_FOLLOWUP_MS: u32 = 500;
const WATCHDOG_INTERVAL_MS: u32 = 500;
/// If `GetLastInputInfo` is ahead of our last hook event by more than this threshold (while input
/// happened recently), assume Windows dropped the hook via `LowLevelHooksTimeout` and reinstall.
const WATCHDOG_STALE_MS: u32 = 500;
/// If Raw Input reports a real physical keyboard event ahead of our last `WH_KEYBOARD_LL` callback
/// by more than this threshold (even while `WH_MOUSE_LL` stays active), reinstall the hooks.
const WATCHDOG_KBD_MISS_MS: u32 = 150;
const WATCHDOG_RECENT_INPUT_WINDOW_MS: u32 = 5_000;
const WATCHDOG_REINSTALL_COOLDOWN_MS: u32 = 2_000;

/// Bitmask flags for modifier tracking inside the hook thread (used to detect emergency hotkey
/// `Ctrl+Alt+Shift+Esc` even while grabbed and suppressing keys locally, or when modifiers were
/// pressed before crossing).
const MOD_LCTRL: u8 = 1 << 0;
const MOD_RCTRL: u8 = 1 << 1;
const MOD_LALT: u8 = 1 << 2;
const MOD_RALT: u8 = 1 << 3;
const MOD_LSHIFT: u8 = 1 << 4;
const MOD_RSHIFT: u8 = 1 << 5;

/// Fake left-control scancode injected by Windows right before Right Alt on AltGr layouts.
const ALTGR_FAKE_LCTRL_SCAN: u32 = 0x021D;

/// `MSLLHOOKSTRUCT.flags` bits indicating software-injected mouse events (`SendInput` / `mouse_event`).
const LLMHF_INJECTED_MASK: u32 = 0x0000_0001 | 0x0000_0002;

/// `KBDLLHOOKSTRUCT.flags` bits indicating software-injected keyboard events (`SendInput` / `keybd_event`).
const LLKHF_INJECTED_MASK: u32 = 0x0000_0010 | 0x0000_0002;

/// Short settle window (ms) after `SetCursorPos(park_pt)` during which an in-flight pre-park
/// `WM_MOUSEMOVE` still carrying the pre-grab edge coordinate is dropped rather than emitted as a
/// giant `pre_grab - park_pt` teleport delta.
const REPARK_SETTLE_MS: u32 = 50;

/// Bit reserved in [`PassthroughTracker::buttons`] for unknown `WM_XBUTTON*` buttons.
const OTHER_XBUTTON_MASK: u8 = 1 << 5;

/// Routing decision for a key or mouse-button event while capture is grabbed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PassthroughDecision {
    /// Forward the event to the engine sink as normal.
    ForwardToSink,
    /// Pass the release directly through to the local OS without forwarding to the engine sink
    /// (completes a key/button press that started while Local before crossing).
    PassThroughLocalOnly,
    /// Suppress locally without forwarding to the engine sink (Windows auto-repeat `WM_KEYDOWN`
    /// for a key that was already pressed locally before crossing).
    SuppressWithoutForwarding,
}

/// Zero-allocation bitset tracking keys and mouse buttons whose press (`down = true`) was passed
/// through to the local OS so their matching release (`down = false`) is never swallowed when grab
/// activates mid-hold.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct PassthroughTracker {
    /// USB HID Usage Page `0x07` usages (`0..256`) currently down on the local OS.
    hid_keys: [u64; 4],
    /// Unmapped Win32 virtual keys (`0..256`) whose press was passed through locally.
    unmapped_vks: [u64; 4],
    /// Whether Windows's synthetic AltGr Left-Control prefix (`0x021D`) is locally down.
    altgr_fake_lctrl: bool,
    /// Mouse buttons (`Button::Left..=Button::Forward`, bits 0..5; unknown XButton, bit 5)
    /// currently down on the local OS.
    buttons: u8,
}

impl PassthroughTracker {
    #[inline]
    fn clear(&mut self) {
        *self = Self::default();
    }

    #[inline]
    fn set_bit(bits: &mut [u64; 4], idx: usize) {
        if idx < 256 {
            bits[idx >> 6] |= 1u64 << (idx & 63);
        }
    }

    #[inline]
    fn clear_bit(bits: &mut [u64; 4], idx: usize) {
        if idx < 256 {
            bits[idx >> 6] &= !(1u64 << (idx & 63));
        }
    }

    #[inline]
    fn has_bit(bits: &[u64; 4], idx: usize) -> bool {
        idx < 256 && (bits[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    fn take_bit(bits: &mut [u64; 4], idx: usize) -> bool {
        if Self::has_bit(bits, idx) {
            Self::clear_bit(bits, idx);
            true
        } else {
            false
        }
    }

    #[inline]
    const fn button_mask(button: Button) -> u8 {
        match button {
            Button::Left => 1 << 0,
            Button::Right => 1 << 1,
            Button::Middle => 1 << 2,
            Button::Back => 1 << 3,
            Button::Forward => 1 << 4,
        }
    }

    #[inline]
    fn is_hid_key_held(&self, usage: u16) -> bool {
        Self::has_bit(&self.hid_keys, usize::from(usage))
    }

    #[inline]
    fn take_hid_key(&mut self, usage: u16) -> bool {
        Self::take_bit(&mut self.hid_keys, usize::from(usage))
    }

    #[inline]
    fn record_local_key(&mut self, usage: u16, down: bool) {
        if down {
            Self::set_bit(&mut self.hid_keys, usize::from(usage));
        } else {
            Self::clear_bit(&mut self.hid_keys, usize::from(usage));
        }
    }

    #[inline]
    fn decide_grabbed_key(&mut self, usage: u16, down: bool) -> PassthroughDecision {
        if !down {
            if self.take_hid_key(usage) {
                PassthroughDecision::PassThroughLocalOnly
            } else {
                PassthroughDecision::ForwardToSink
            }
        } else if self.is_hid_key_held(usage) {
            // Auto-repeat for a key whose press went to the local OS: don't forward (otherwise the
            // remote would receive a down whose matching up goes locally instead of remotely) and
            // suppress locally so repeats don't leak into the local app while controlling remote.
            PassthroughDecision::SuppressWithoutForwarding
        } else {
            PassthroughDecision::ForwardToSink
        }
    }

    #[cfg(test)]
    #[inline]
    fn is_button_held(&self, button: Button) -> bool {
        (self.buttons & Self::button_mask(button)) != 0
    }

    #[inline]
    fn clear_button(&mut self, button: Button) {
        self.buttons &= !Self::button_mask(button);
    }

    #[inline]
    fn take_button(&mut self, button: Button) -> bool {
        let mask = Self::button_mask(button);
        if (self.buttons & mask) != 0 {
            self.buttons &= !mask;
            true
        } else {
            false
        }
    }

    #[inline]
    fn record_local_button(&mut self, button: Button, down: bool) {
        let mask = Self::button_mask(button);
        if down {
            self.buttons |= mask;
        } else {
            self.buttons &= !mask;
        }
    }

    #[inline]
    fn decide_grabbed_button(&mut self, button: Button, down: bool) -> PassthroughDecision {
        if !down {
            if self.take_button(button) {
                PassthroughDecision::PassThroughLocalOnly
            } else {
                PassthroughDecision::ForwardToSink
            }
        } else {
            // Mouse buttons never hardware auto-repeat: a fresh press while grabbed supersedes any
            // stale local bit (e.g. if a previous release happened on the UAC/lock desktop).
            self.clear_button(button);
            PassthroughDecision::ForwardToSink
        }
    }

    #[inline]
    fn handle_altgr_fake_lctrl(&mut self, down: bool, grabbed: bool) -> bool {
        if !grabbed {
            self.altgr_fake_lctrl = down;
            false
        } else if !down && self.altgr_fake_lctrl {
            self.altgr_fake_lctrl = false;
            false
        } else {
            true
        }
    }

    #[inline]
    fn handle_unmapped_vk(&mut self, vk: u32, down: bool, grabbed: bool) -> bool {
        let idx = vk as usize;
        if !grabbed {
            if down {
                Self::set_bit(&mut self.unmapped_vks, idx);
            } else {
                Self::clear_bit(&mut self.unmapped_vks, idx);
            }
            false
        } else {
            down || !Self::take_bit(&mut self.unmapped_vks, idx)
        }
    }

    #[inline]
    fn handle_unknown_xbutton(&mut self, down: bool, grabbed: bool) -> bool {
        if !grabbed {
            if down {
                self.buttons |= OTHER_XBUTTON_MASK;
            } else {
                self.buttons &= !OTHER_XBUTTON_MASK;
            }
            false
        } else if !down && (self.buttons & OTHER_XBUTTON_MASK) != 0 {
            self.buttons &= !OTHER_XBUTTON_MASK;
            false
        } else {
            true
        }
    }
}

/// Lock-free cross-thread control block shared between [`WindowsCapture`] and the hook thread.
struct SharedCaptureControl {
    cursor_effect: std::sync::Mutex<()>,
    environment: std::sync::OnceLock<EnvironmentSink>,
    blocks: AtomicU8,
    desired_grab: AtomicBool,
    /// Monotonic generation bumped on every grab state transition (`set_grab` or emergency
    /// release) so the hook thread never mistakes a stale `grab_active` for the current grab.
    grab_gen: AtomicU64,
    /// Set while recovering from a panic inside the sink (or transiently during emergency release)
    /// so local input is never trapped.
    emergency_released: AtomicBool,
    hook_thread_id: AtomicU32,
    running: AtomicBool,
    last_hook_tick: AtomicU32,
    last_kbd_hook_tick: AtomicU32,
    last_raw_kbd_tick: AtomicU32,
    shield: CursorShieldHandle,
}

impl SharedCaptureControl {
    fn new() -> Self {
        Self {
            cursor_effect: Default::default(),
            environment: Default::default(),
            blocks: AtomicU8::new(0),
            desired_grab: AtomicBool::new(false),
            grab_gen: AtomicU64::new(0),
            emergency_released: AtomicBool::new(false),
            hook_thread_id: AtomicU32::new(0),
            running: AtomicBool::new(false),
            last_hook_tick: AtomicU32::new(0),
            last_kbd_hook_tick: AtomicU32::new(0),
            last_raw_kbd_tick: AtomicU32::new(0),
            shield: CursorShieldHandle::new(),
        }
    }
}

/// Thread-local state accessed exclusively by the hook thread (zero mutexes on the hot path).
struct HookState {
    sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>,
    control: Arc<SharedCaptureControl>,
    display_cache: Arc<DisplayCache>,
    cached_gen: u64,
    cached_snap: Arc<DisplaySnapshot>,
    capture_hwnd: Option<HWND>,
    grab_active: bool,
    active_grab_gen: u64,
    park_pt: POINT,
    park_scale: f32,
    park_logical: (f64, f64),
    pre_grab_pt: Option<POINT>,
    last_repark_from: Option<POINT>,
    last_repark_tick: u32,
    /// The first sample after a park has not been judged yet: only that one can have been
    /// computed before the park, because Windows waits for the hook between two samples.
    repark_probe: bool,
    // Park point and tick of the last grab release, for `is_stale_post_release_event`.
    released_park: Option<POINT>,
    released_tick: u32,
    release_noted: bool,
    /// The entry placement of this release has passed the hook.
    release_placed: bool,
    /// The first sample after that placement has not been judged yet.
    release_probe: bool,
    /// The hand's last movement (physical pixels) and its tick, for those two samples.
    last_hand: Option<(i32, i32, u32)>,
    last_clamped_phys: Option<POINT>,
    held_mods: u8,
    passthrough: PassthroughTracker,
    raw_input: RawInputTracker,
    scroll_synth: TrackpadScrollSynthesizer,
}

impl HookState {
    #[inline]
    fn ensure_fresh_displays(&mut self) -> bool {
        let gen = self.display_cache.generation();
        if gen != self.cached_gen {
            self.cached_snap = self.display_cache.snapshot();
            self.cached_gen = gen;
            if self.is_parked_for_current_grab() {
                let old_park = self.park_pt;
                self.recompute_park_point(self.park_pt);
                self.note_repark(old_park, tick_now());
                self.apply_park(true, true);
            }
            true
        } else {
            false
        }
    }

    #[inline]
    fn note_repark(&mut self, from_pt: POINT, now_tick: u32) {
        self.last_repark_from = Some(from_pt);
        self.last_repark_tick = now_tick;
        self.repark_probe = true;
    }

    /// What the hand did in its last report, when that was a moment ago; zero from rest.
    #[inline]
    fn hand_hint(&self, now_tick: u32) -> (f64, f64) {
        self.last_hand
            .filter(|(_, _, at)| now_tick.wrapping_sub(*at) <= HAND_HINT_MS as u32)
            .map_or((0.0, 0.0), |(dx, dy, _)| (f64::from(dx), f64::from(dy)))
    }

    /// Detect and drop an in-flight `WM_MOUSEMOVE` queued right before `SetCursorPos(park_pt)`
    /// whose `pt` still references `old_pt` (e.g. the display edge) rather than `park_pt`.
    ///
    /// `hardware` is false for a move another program injected and for one without motion.
    /// Such a move is judged by distance alone and changes nothing: the sample the device left
    /// over can still come after it.
    fn is_stale_pre_repark_event(&mut self, pt: POINT, now_tick: u32, hardware: bool) -> bool {
        let Some(old_pt) = self.last_repark_from else {
            return false;
        };
        if !hardware {
            return now_tick.wrapping_sub(self.last_repark_tick) <= REPARK_SETTLE_MS
                && sample_from_before_move(as_f64(pt), as_f64(old_pt), as_f64(self.park_pt), None);
        }
        if now_tick.wrapping_sub(self.last_repark_tick) > REPARK_SETTLE_MS {
            self.last_repark_from = None;
            return false;
        }
        let jump_dx = i64::from(self.park_pt.x) - i64::from(old_pt.x);
        let jump_dy = i64::from(self.park_pt.y) - i64::from(old_pt.y);
        let jump2 = jump_dx * jump_dx + jump_dy * jump_dy;
        if jump2 <= 32 * 32 {
            self.last_repark_from = None;
            return false;
        }
        // A fast hand's leftover lies far from `old_pt` too. The first sample after the park
        // is judged with what the hand was doing; later ones by distance alone, as before.
        let hint = std::mem::take(&mut self.repark_probe).then(|| self.hand_hint(now_tick));
        let stale = sample_from_before_move(as_f64(pt), as_f64(old_pt), as_f64(self.park_pt), hint);
        if let (Some((hint_x, hint_y)), true) = (hint, crate::trace_focus_enabled()) {
            tracing::info!(
                target: "seam_focus",
                px = pt.x,
                py = pt.y,
                before_px = old_pt.x,
                before_py = old_pt.y,
                park_px = self.park_pt.x,
                park_py = self.park_pt.y,
                hint_x,
                hint_y,
                stale,
                ms_after_park = now_tick.wrapping_sub(self.last_repark_tick),
                "windows capture first move after park"
            );
        }
        if !stale {
            self.last_repark_from = None;
        }
        stale
    }

    /// Remember where the hidden cursor was parked when the grab was released. Runs on the first
    /// hook event after `set_grab(false)` or in `exit_grab`, whichever comes first.
    #[inline]
    fn note_release(&mut self, now_tick: u32) {
        if self.grab_active && !self.release_noted {
            self.release_noted = true;
            self.released_park = Some(self.park_pt);
            self.released_tick = now_tick;
        }
    }

    /// Mirror of `is_stale_pre_repark_event` for the release direction. Windows computes a
    /// hardware move's `pt` before calling the hook and applies it after the hook returns. A
    /// sample computed from the park point while the grab was being released can therefore be
    /// applied after the entry warp and pull the visible cursor back to the display centre.
    /// Drop such a sample: it lies next to the old park point while the cursor has already been
    /// placed (`last_clamped_phys`) far from it.
    fn is_stale_post_release_event(&mut self, pt: POINT, now_tick: u32) -> bool {
        let (Some(park), Some(anchor)) = (self.released_park, self.last_clamped_phys) else {
            return false;
        };
        if now_tick.wrapping_sub(self.released_tick) > REPARK_SETTLE_MS {
            self.released_park = None;
            return false;
        }
        let dist2 = |a: POINT, b: POINT| {
            let dx = i64::from(a.x) - i64::from(b.x);
            let dy = i64::from(a.y) - i64::from(b.y);
            dx * dx + dy * dy
        };
        // As in `is_stale_pre_repark_event`: the first sample after the placement can be a
        // fast hand's leftover, far from the park point. Only the first: `anchor` follows the
        // cursor, so later it is no longer where the cursor was placed.
        let hint = std::mem::take(&mut self.release_probe).then(|| self.hand_hint(now_tick));
        if dist2(anchor, park) <= 32 * 32 {
            return false;
        }
        let stale = sample_from_before_move(as_f64(pt), as_f64(park), as_f64(anchor), hint);
        if !stale {
            // A fresh sample: no later one can be the leftover.
            self.released_park = None;
        }
        if let (Some((hint_x, hint_y)), true) = (hint, crate::trace_focus_enabled()) {
            tracing::info!(
                target: "seam_focus",
                px = pt.x,
                py = pt.y,
                park_px = park.x,
                park_py = park.y,
                placed_px = anchor.x,
                placed_py = anchor.y,
                hint_x,
                hint_y,
                stale,
                ms_after_release = now_tick.wrapping_sub(self.released_tick),
                "windows capture first move after placement"
            );
        }
        stale
    }

    /// Park at the center of the **largest** physical display so very fast flicks have maximum
    /// single-packet headroom in every direction (no edge clamping).
    fn recompute_park_point(&mut self, fallback_pt: POINT) {
        if let Some(d) = self.cached_snap.largest_or_primary() {
            self.park_pt = d.phys_center();
            self.park_scale = d.info.scale.max(0.25);
            let (lx, ly) = d.phys_to_local(self.park_pt.x, self.park_pt.y);
            self.park_logical = (f64::from(d.info.local_x) + lx, f64::from(d.info.local_y) + ly);
        } else {
            self.park_pt = fallback_pt;
            self.park_scale = 1.0;
            self.park_logical = (f64::from(fallback_pt.x), f64::from(fallback_pt.y));
        }
    }

    fn enter_grab(&mut self) {
        let current_gen = self.control.grab_gen.load(Ordering::Acquire);
        if self.grab_active && self.active_grab_gen == current_gen {
            return;
        }
        self.ensure_fresh_displays();

        let mut cur_pt = POINT::default();
        // SAFETY: `GetCursorPos` writes to our stack `POINT`.
        let got_pos = unsafe { GetCursorPos(&mut cur_pt) }.is_ok();
        let ref_pt = if got_pos {
            cur_pt
        } else {
            self.last_clamped_phys.unwrap_or_default()
        };
        self.pre_grab_pt = Some(ref_pt);
        self.recompute_park_point(ref_pt);

        // Clear the pre-grab local cursor anchor so the first post-ungrab move computes its delta
        // from the engine's `WarpLocal` position (or `(0, 0)` if no warp occurs) rather than a
        // stale pre-grab edge or center park point.
        self.release_noted = false;
        self.release_placed = false;
        self.release_probe = false;
        self.released_park = None;
        self.last_clamped_phys = None;
        self.grab_active = true;
        self.active_grab_gen = current_gen;
        self.note_repark(ref_pt, tick_now());

        // Park once at the center of the largest display and show our process-bound shield without
        // calling `ClipCursor`: `WH_MOUSE_LL` suppression holds the cursor at `park_pt` while
        // keeping `MSLLHOOKSTRUCT.pt` completely unclipped for fast flicks.
        self.apply_park(true, true);
    }

    fn apply_park(&self, move_cursor: bool, show_shield: bool) {
        self.commit_park(|| {
            if move_cursor {
                if crate::trace_focus_enabled() {
                    tracing::info!(
                        target: "seam_focus",
                        park_px = self.park_pt.x,
                        park_py = self.park_pt.y,
                        show_shield,
                        grab_gen = self.active_grab_gen,
                        "windows capture park cursor"
                    );
                }
                repark_cursor(self.park_pt);
            }
            if show_shield {
                self.control.shield.show_at(self.park_pt);
            }
        });
    }

    fn commit_park(&self, apply: impl FnOnce()) {
        let _guard = self
            .control
            .cursor_effect
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.is_parked_for_current_grab() {
            apply();
        }
    }

    fn exit_grab(&mut self, restore_pre_grab_pos: bool) -> ScrollTimerAction {
        let current_gen = self.control.grab_gen.load(Ordering::Acquire);
        let timer_act = self.scroll_synth.reset();
        if !self.grab_active {
            // Still ensure no stale clip or shield remains visible.
            cursor::unclip_cursor();
            self.control.shield.hide();
            self.active_grab_gen = current_gen;
            return timer_act;
        }
        self.note_release(tick_now());
        self.grab_active = false;
        self.active_grab_gen = current_gen;
        self.last_repark_from = None;
        cursor::unclip_cursor();
        self.control.shield.hide();

        if restore_pre_grab_pos {
            if let Some(pt) = self.pre_grab_pt.take() {
                repark_cursor(pt);
                let (clamped, _) = self.cached_snap.clamp_phys_point(pt);
                self.last_clamped_phys = Some(clamped);
            }
        } else {
            self.pre_grab_pt = None;
            // Preserve `last_clamped_phys` if a `WarpLocal` (`SEAM_MAGIC`) or post-ungrab local
            // move already anchored it before `WM_SEAM_SET_GRAB` ran.
        }
        timer_act
    }

    /// Suspend transient grab visuals and input tracking on sleep, session lock, or fast user
    /// switch away. A later crossing can request a fresh grab.
    fn on_session_suspend(&mut self) -> ScrollTimerAction {
        self.control.desired_grab.store(false, Ordering::Release);
        crate::warp::end_gap();
        self.held_mods = 0;
        self.passthrough.clear();
        let timer_act = self.scroll_synth.reset();
        if self.grab_active {
            self.grab_active = false;
            self.control.shield.hide();
        }
        timer_act
    }

    /// Re-assert grab park point and shield after display changes, wake from sleep, session
    /// unlock, fast user switch return, or UAC secure desktop return.
    ///
    /// Returns `(scroll_timer_action, should_reassert_os_park_and_shield)`.
    fn prepare_environment_recovery(&mut self, fresh_snap: Option<Arc<DisplaySnapshot>>) -> (ScrollTimerAction, Option<POINT>) {
        if let Some(snap) = fresh_snap {
            self.cached_snap = snap;
            self.cached_gen = self.display_cache.generation();
        }
        self.held_mods = 0;
        self.passthrough.clear();
        let timer_act = self.scroll_synth.reset();

        if self.is_effectively_grabbed() {
            let current_gen = self.control.grab_gen.load(Ordering::Acquire);
            let old_park = self.park_pt;
            self.recompute_park_point(self.park_pt);
            self.note_repark(old_park, tick_now());
            self.release_noted = false;
            self.release_placed = false;
            self.release_probe = false;
            self.released_park = None;
            self.last_clamped_phys = None;
            self.grab_active = true;
            self.active_grab_gen = current_gen;
            (timer_act, Some(self.park_pt))
        } else {
            (timer_act, None)
        }
    }

    /// Returns `true` when input should be treated as grabbed (suppressed locally and forwarded
    /// to the remote host).
    ///
    /// Driven strictly by `desired_grab` (never `grab_active || desired_grab`) so that the instant
    /// `set_grab(false)` runs, moves/buttons/keys revert to local passthrough immediately without
    /// waiting for `WM_SEAM_SET_GRAB` to be pumped.
    #[inline]
    fn is_effectively_grabbed(&self) -> bool {
        !self.control.emergency_released.load(Ordering::Acquire)
            && self.control.desired_grab.load(Ordering::Acquire)
    }

    /// Returns `true` ONLY when `enter_grab()` has parked the cursor at `self.park_pt` for the
    /// currently desired grab generation (both `grab_active` and `desired_grab` are true with no
    /// intervening ungrab/re-grab transition).
    #[inline]
    fn is_parked_for_current_grab(&self) -> bool {
        self.grab_active
            && self.is_effectively_grabbed()
            && self.active_grab_gen == self.control.grab_gen.load(Ordering::Acquire)
    }

    #[inline]
    fn update_modifier(&mut self, usage: u16, down: bool) {
        let bit = match usage {
            hid::KEY_LEFT_CONTROL => MOD_LCTRL,
            hid::KEY_RIGHT_CONTROL => MOD_RCTRL,
            hid::KEY_LEFT_ALT => MOD_LALT,
            hid::KEY_RIGHT_ALT => MOD_RALT,
            hid::KEY_LEFT_SHIFT => MOD_LSHIFT,
            hid::KEY_RIGHT_SHIFT => MOD_RSHIFT,
            _ => return,
        };
        if down {
            self.held_mods |= bit;
        } else {
            self.held_mods &= !bit;
        }
    }

    #[inline]
    fn emergency_hotkey_triggered_with_async(&self, usage: u16, down: bool, async_mods: u8) -> bool {
        if !down || usage != hid::KEY_ESCAPE {
            return false;
        }
        let combined = self.held_mods | async_mods;
        let ctrl = (combined & (MOD_LCTRL | MOD_RCTRL)) != 0;
        let alt = (combined & (MOD_LALT | MOD_RALT)) != 0;
        let shift = (combined & (MOD_LSHIFT | MOD_RSHIFT)) != 0;
        ctrl && alt && shift
    }

    /// Seam placed the cursor at `pt` while this computer holds it. The first placement after
    /// a release arms the check of the sample that follows it.
    #[inline]
    fn note_placement(&mut self, pt: POINT) {
        self.record_warp_anchor(pt);
        // A placement made inside a hook call can come before any hook event has noted the
        // release: the grab is then still recorded as active.
        let released = self.released_park.is_some() || (self.grab_active && !self.release_noted);
        if released && !self.release_placed {
            self.release_placed = true;
            self.release_probe = true;
        }
    }

    #[inline]
    fn record_warp_anchor(&mut self, pt: POINT) {
        self.ensure_fresh_displays();
        let (clamped, _) = self.cached_snap.clamp_phys_point(pt);
        self.last_clamped_phys = Some(clamped);
    }

    /// Process a `WM_MOUSEMOVE` event, returning `(suppress, need_repark)`.
    #[cfg(test)]
    fn process_mouse_move(
        &mut self,
        pt: POINT,
        cur_os_pt: Option<POINT>,
        is_seam_magic: bool,
    ) -> (bool, Option<POINT>) {
        self.process_mouse_move_ex(pt, cur_os_pt, is_seam_magic, false, tick_now())
    }

    /// Process a `WM_MOUSEMOVE` event with software-injection flag and tick timestamp, returning
    /// `(suppress, need_repark)`.
    ///
    /// `cur_os_pt` is the current OS cursor position queried *before* this hook returns (so in
    /// `WH_MOUSE_LL`, `pt - origin` equals the exact OS-accelerated delta even if another window
    /// nudged the cursor off `park_pt`, and when `origin == park_pt` no `SetCursorPos` call is
    /// needed because suppressing the hook leaves the cursor at `park_pt`).
    fn process_mouse_move_ex(
        &mut self,
        pt: POINT,
        cur_os_pt: Option<POINT>,
        is_seam_magic: bool,
        is_injected: bool,
        now_tick: u32,
    ) -> (bool, Option<POINT>) {
        if !self.is_effectively_grabbed() {
            self.note_release(now_tick);
        }
        // Ignore our own synthetic `SendInput` events, while syncing our local position tracker
        // whenever we are not parked for an active grab (including immediately after
        // `set_grab(false)` when `WarpLocal` places the cursor at the return edge).
        if is_seam_magic {
            if !self.is_parked_for_current_grab() {
                self.note_placement(pt);
            }
            return (false, None);
        }

        // Foreign software-injected mouse moves (`LLMHF_INJECTED` from e.g. Logitech Options+,
        // touchpad drivers, pen/tablet):
        // - When ungrabbed: pass through locally and update anchor so they never trigger false
        //   edge crossings.
        // - When grabbed & parked: forward relative deltas tagged as `SyntheticInput::Move` so
        //   legit devices still work when `combine_devices == true`, while the focus state machine
        //   suppresses them without triggering `FocusTake` when `combine_devices == false`.
        if is_injected && !self.is_parked_for_current_grab() {
            if self.is_effectively_grabbed() {
                return (true, None);
            }
            self.record_warp_anchor(pt);
            return (false, None);
        }

        if self.is_parked_for_current_grab() {
            let origin = cur_os_pt.unwrap_or(self.park_pt);
            let hardware = !is_injected && (pt.x != origin.x || pt.y != origin.y);
            if self.is_stale_pre_repark_event(pt, now_tick, hardware) {
                return (true, None);
            }
            let drifted = origin.x != self.park_pt.x || origin.y != self.park_pt.y;
            let raw_dx = pt.x - origin.x;
            let raw_dy = pt.y - origin.y;
            if raw_dx == 0 && raw_dy == 0 {
                // Synthetic re-park or zero-motion event: suppress silently (and re-park if
                // something moved the OS cursor off `park_pt`).
                if drifted {
                    self.note_repark(origin, now_tick);
                }
                let need_repark = drifted.then_some(self.park_pt);
                return (true, need_repark);
            }
            if !is_injected {
                self.last_hand = Some((raw_dx, raw_dy, now_tick));
            }
            let scale = f64::from(self.park_scale);
            let dx = f64::from(raw_dx) / scale;
            let dy = f64::from(raw_dy) / scale;
            let (lx, ly) = self.park_logical;
            let ev = if is_injected {
                CapturedEvent::Synthetic(SyntheticInput::Move { dx, dy })
            } else {
                CapturedEvent::Move {
                    x: lx,
                    y: ly,
                    dx,
                    dy,
                }
            };
            let sink_suppress = (self.sink)(ev);
            // Only re-park if something external moved the OS cursor away from `park_pt`; normal
            // suppressed moves leave the OS cursor right at `park_pt` with zero `SetCursorPos`
            // syscalls on the hot path.
            let need_repark =
                (drifted && self.is_parked_for_current_grab()).then_some(self.park_pt);
            if need_repark.is_some() {
                self.note_repark(origin, now_tick);
            }
            let suppress = (sink_suppress || self.is_effectively_grabbed())
                && !self.control.emergency_released.load(Ordering::Acquire);
            return (suppress, need_repark);
        }

        if self.is_stale_post_release_event(pt, now_tick) {
            if crate::trace_focus_enabled() {
                tracing::info!(
                    target: "seam_focus",
                    px = pt.x,
                    py = pt.y,
                    "windows capture dropped stale park-origin move after release"
                );
            }
            return (true, None);
        }

        self.ensure_fresh_displays();
        let prev = self.last_clamped_phys;
        let (lx, ly, clamped, disp) = self.cached_snap.phys_to_logical(pt);
        let scale = disp.map(|d| f64::from(d.info.scale).max(0.25)).unwrap_or(1.0);
        let (dx, dy) = match prev {
            Some(p) => (
                f64::from(pt.x - p.x) / scale,
                f64::from(pt.y - p.y) / scale,
            ),
            None => (0.0, 0.0),
        };
        if let Some(p) = prev.filter(|p| p.x != pt.x || p.y != pt.y) {
            self.last_hand = Some((pt.x - p.x, pt.y - p.y, now_tick));
        }

        let ev = CapturedEvent::Move {
            x: lx,
            y: ly,
            dx,
            dy,
        };
        let sink_suppress = (self.sink)(ev);
        let now_grabbed = self.is_effectively_grabbed();
        let emergency_released = self.control.emergency_released.load(Ordering::Acquire);
        let should_suppress = (sink_suppress || now_grabbed) && !emergency_released;
        if !should_suppress {
            self.last_clamped_phys = Some(clamped);
            if dx != 0.0 || dy != 0.0 {
                super::note_local_pointer_move();
            }
        }
        (should_suppress, None)
    }

    /// Process a mapped mouse button press/release, returning whether to suppress it locally.
    #[cfg(test)]
    fn process_mouse_button(&mut self, button: Button, down: bool) -> bool {
        self.process_mouse_button_ex(button, down, false)
    }

    fn process_mouse_button_ex(&mut self, button: Button, down: bool, is_injected: bool) -> bool {
        let grabbed = self.is_effectively_grabbed();
        let ev = if is_injected {
            CapturedEvent::Synthetic(SyntheticInput::Button { button, down })
        } else {
            CapturedEvent::Button { button, down }
        };
        if grabbed {
            match self.passthrough.decide_grabbed_button(button, down) {
                PassthroughDecision::PassThroughLocalOnly => return (self.sink)(ev),
                PassthroughDecision::SuppressWithoutForwarding => return true,
                PassthroughDecision::ForwardToSink => {}
            }
        }

        let sink_suppress = (self.sink)(ev);
        let now_grabbed = self.is_effectively_grabbed();
        let emergency_released = self.control.emergency_released.load(Ordering::Acquire);
        let should_suppress = (sink_suppress || now_grabbed) && !emergency_released;
        if !should_suppress {
            self.passthrough.record_local_button(button, down);
        } else if !down {
            self.passthrough.take_button(button);
        }
        should_suppress
    }

    /// Process a `WM_MOUSEWHEEL` or `WM_MOUSEHWHEEL` event and emit [`CapturedEvent::Scroll`]
    /// with Raw Input device classification (`Mouse` vs. `Trackpad`) and synthesized trackpad
    /// phases.
    #[cfg(test)]
    fn process_wheel_event(
        &mut self,
        raw_dx: i16,
        raw_dy: i16,
        now_ms: u32,
    ) -> (bool, ScrollTimerAction) {
        self.process_wheel_event_ex(raw_dx, raw_dy, now_ms, false)
    }

    fn process_wheel_event_ex(
        &mut self,
        raw_dx: i16,
        raw_dy: i16,
        now_ms: u32,
        is_injected: bool,
    ) -> (bool, ScrollTimerAction) {
        let grabbed = self.is_effectively_grabbed();
        if is_injected && !grabbed {
            return (false, ScrollTimerAction::None);
        }
        let raw_delta = if raw_dy != 0 { raw_dy } else { raw_dx };
        let device = self.raw_input.classify_wheel(raw_delta, now_ms);
        let (preceding_ended, scroll_ev, timer_action) =
            self.scroll_synth.on_wheel(device, raw_dx, raw_dy, now_ms);

        let wrap = |ev| {
            if is_injected {
                CapturedEvent::Synthetic(SyntheticInput::Scroll(ev))
            } else {
                CapturedEvent::Scroll(ev)
            }
        };

        if let Some(ended) = preceding_ended {
            let _ = (self.sink)(wrap(ended));
        }

        let sink_suppress = (self.sink)(wrap(scroll_ev));
        let now_grabbed = self.is_effectively_grabbed();
        let emergency_released = self.control.emergency_released.load(Ordering::Acquire);
        let suppress = (now_grabbed || sink_suppress) && !emergency_released;
        (suppress, timer_action)
    }

    /// Handle the 80 ms trackpad scroll idle timer firing: emit a zero-delta `ScrollPhase::Ended`
    /// event if the gesture has been idle for >= 80 ms.
    fn on_trackpad_scroll_timer(&mut self, now_ms: u32) -> ScrollTimerAction {
        let (ended, action) = self.scroll_synth.on_idle_timer(now_ms);
        if let Some(ev) = ended {
            let _ = (self.sink)(CapturedEvent::Scroll(ev));
        }
        action
    }

    /// Process a keyboard event, returning `(suppress, triggered_emergency_release)`.
    #[cfg(test)]
    fn process_key_event(
        &mut self,
        usage: Option<u16>,
        scan_code: u32,
        vk_code: u32,
        down: bool,
        async_mods: u8,
    ) -> (bool, bool) {
        self.process_key_event_ex(usage, scan_code, vk_code, down, async_mods, false)
    }

    fn process_key_event_ex(
        &mut self,
        usage: Option<u16>,
        scan_code: u32,
        vk_code: u32,
        down: bool,
        async_mods: u8,
        is_injected: bool,
    ) -> (bool, bool) {
        let grabbed = self.is_effectively_grabbed();

        let Some(usage) = usage else {
            let suppress = if scan_code == ALTGR_FAKE_LCTRL_SCAN {
                self.passthrough.handle_altgr_fake_lctrl(down, grabbed)
            } else {
                self.passthrough.handle_unmapped_vk(vk_code, down, grabbed)
            };
            return (suppress, false);
        };

        if !is_injected {
            // Always update tracked modifiers in BOTH Local and grabbed modes before any passthrough
            // short-circuit so `Ctrl+Alt+Shift+Esc` works even if modifiers were held before crossing.
            self.update_modifier(usage, down);

            // Emergency release hotkey (`Ctrl+Alt+Shift+Esc`): force-ungrab directly inside the hook
            // thread, notify the engine with `CapturedEvent::EmergencyRelease` so it returns to Local
            // and sends `Leave`, then reset emergency/bypass flags so future crossings work normally.
            if grabbed && self.emergency_hotkey_triggered_with_async(usage, down, async_mods) {
                tracing::warn!("Emergency hotkey Ctrl+Alt+Shift+Esc triggered — releasing grab");
                let control = Arc::clone(&self.control);
                let guard = control.cursor_effect.lock().unwrap_or_else(|e| e.into_inner());
                let restore = self.is_parked_for_current_grab();
                self.control.desired_grab.store(false, Ordering::Release);
                crate::warp::end_gap();
                self.control.grab_gen.fetch_add(1, Ordering::AcqRel);
                self.control
                    .emergency_released
                    .store(true, Ordering::Release);
                // Restore on this hook before notifying the engine. A queued restore
                // could otherwise overwrite the edge warp from a subsequent grant.
                let timer = self.exit_grab(restore);
                drop(guard);
                apply_scroll_timer(self.capture_hwnd, timer);
                let _ = (self.sink)(CapturedEvent::EmergencyRelease);
                // Reset bypass/emergency flag now that the engine has processed `EmergencyRelease`
                // so the next crossing works normally. (If `sink` panicked, `catch_unwind` keeps
                // `emergency_released = true`.)
                self.control
                    .emergency_released
                    .store(false, Ordering::Release);
                // Suppress the Escape key itself so it doesn't close a local dialog.
                return (true, true);
            }
        }

        let ev = if is_injected {
            CapturedEvent::Synthetic(SyntheticInput::Key { usage, down })
        } else {
            CapturedEvent::Key { usage, down }
        };
        if grabbed {
            match self.passthrough.decide_grabbed_key(usage, down) {
                // The session may already have released this local key at the crossing.
                PassthroughDecision::PassThroughLocalOnly => return ((self.sink)(ev), false),
                PassthroughDecision::SuppressWithoutForwarding => return (true, false),
                PassthroughDecision::ForwardToSink => {}
            }
        }

        let sink_suppress = (self.sink)(ev);
        let now_grabbed = self.is_effectively_grabbed();
        let emergency_released = self.control.emergency_released.load(Ordering::Acquire);
        let should_suppress = (sink_suppress || now_grabbed) && !emergency_released;
        if !should_suppress {
            self.passthrough.record_local_key(usage, down);
        } else if !down {
            self.passthrough.take_hid_key(usage);
        }
        (should_suppress, false)
    }
}

thread_local! {
    static HOOK_STATE: RefCell<Option<HookState>> = const { RefCell::new(None) };
    /// Guards synthetic `SetCursorPos` re-parking so any re-entrant hook invocation is ignored
    /// without touching `HOOK_STATE`.
    static IN_REPARK: Cell<bool> = const { Cell::new(false) };
    /// Captures a `SEAM_MAGIC` warp coordinate if `SendInput` ever re-enters `low_level_mouse_proc`
    /// synchronously while `HOOK_STATE` is mutably borrowed by the outer hook frame.
    static PENDING_WARP_PHYS: Cell<Option<POINT>> = const { Cell::new(None) };
}

/// Apply a [`ScrollTimerAction`] to the capture thread's hidden window (safe to call outside any
/// `HOOK_STATE` borrow).
#[inline]
fn apply_scroll_timer(hwnd: Option<HWND>, action: ScrollTimerAction) {
    let Some(hwnd) = hwnd else {
        return;
    };
    match action {
        ScrollTimerAction::None => {}
        ScrollTimerAction::Arm(ms) => {
            // SAFETY: `hwnd` is owned by the calling capture thread; `SetTimer` resets any
            // existing timer with `SCROLL_END_TIMER_ID`.
            let _ = unsafe { SetTimer(Some(hwnd), SCROLL_END_TIMER_ID, ms.max(1), None) };
        }
        ScrollTimerAction::Cancel => {
            // SAFETY: `hwnd` is owned by the calling capture thread.
            let _ = unsafe { KillTimer(Some(hwnd), SCROLL_END_TIMER_ID) };
        }
    }
}

/// Arm the one-shot follow-up re-assert timer after wake/unlock/display-change/UAC recovery.
#[inline]
fn arm_recovery_followup_timer(hwnd: Option<HWND>) {
    if let Some(hwnd) = hwnd {
        // SAFETY: `hwnd` is owned by the calling capture thread.
        let _ = unsafe {
            SetTimer(
                Some(hwnd),
                RECOVERY_REASSERT_TIMER_ID,
                RECOVERY_FOLLOWUP_MS,
                None,
            )
        };
    }
}

#[inline]
fn as_f64(pt: POINT) -> (f64, f64) {
    (f64::from(pt.x), f64::from(pt.y))
}

/// Re-park the cursor at `pt` while suppressing any synthetic hook re-entry.
#[inline]
fn repark_cursor(pt: POINT) {
    IN_REPARK.set(true);
    // SAFETY: `SetCursorPos` takes plain integer desktop coordinates.
    let _ = unsafe { SetCursorPos(pt.x, pt.y) };
    IN_REPARK.set(false);
}

/// Read current tick count (`GetTickCount`, ~2 ns from `KUSER_SHARED_DATA`).
#[inline]
fn tick_now() -> u32 {
    // SAFETY: `GetTickCount` has no preconditions.
    unsafe { GetTickCount() }
}

/// Query current physical cursor position without modifying it.
#[inline]
fn current_cursor_pos() -> Option<POINT> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes to our stack `POINT`.
    unsafe { GetCursorPos(&mut pt) }.ok().map(|()| pt)
}

/// Query physical modifier key state via `GetAsyncKeyState` as a fallback for modifiers held
/// before capture hooks started. Called only on grabbed `Escape` press.
#[inline]
fn query_async_mods() -> u8 {
    // SAFETY: `GetAsyncKeyState` takes plain virtual-key constants with no pointer arguments.
    unsafe {
        let mut mods = 0u8;
        if GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 {
            mods |= MOD_LCTRL;
        }
        if GetAsyncKeyState(i32::from(VK_MENU.0)) < 0 {
            mods |= MOD_LALT;
        }
        if GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 {
            mods |= MOD_LSHIFT;
        }
        mods
    }
}

/// Create the hidden unshown top-level tool window on the capture thread so it can receive
/// Raw Input (`WM_INPUT`), `WM_DISPLAYCHANGE`, `WM_DPICHANGED`, `WM_POWERBROADCAST`,
/// `WM_WTSSESSION_CHANGE`, and window timers (`SCROLL_END_TIMER_ID`, `RECOVERY_REASSERT_TIMER_ID`).
fn create_capture_hidden_window() -> Option<HWND> {
    // SAFETY: `GetModuleHandleW(None)` returns the current executable module handle.
    let hinstance = unsafe { GetModuleHandleW(None) }.ok();

    REGISTER_CAPTURE_CLASS.call_once(|| {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(capture_wnd_proc),
            hInstance: hinstance.map(Into::into).unwrap_or_default(),
            lpszClassName: CAPTURE_WINDOW_CLASS,
            ..Default::default()
        };
        // SAFETY: Static class name and valid window procedure pointer.
        unsafe {
            RegisterClassW(&wc);
        }
    });

    // Deliberately create an unshown top-level tool window (parent `None`, NOT `HWND_MESSAGE`)
    // so Windows delivers broadcast `WM_DISPLAYCHANGE`, `WM_POWERBROADCAST`, and
    // `WM_WTSSESSION_CHANGE` in addition to `WM_INPUT` (`RIDEV_INPUTSINK`).
    // SAFETY: Valid registered class name and Win32 styles; window is never shown.
    match unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            CAPTURE_WINDOW_CLASS,
            w!("SeamCaptureHidden"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            hinstance.map(Into::into),
            None,
        )
    } {
        Ok(hwnd) => Some(hwnd),
        Err(err) => {
            tracing::warn!(error = %err, "Failed to create hidden capture window for Raw Input / session notifications");
            None
        }
    }
}

/// Window procedure for the capture thread's hidden unshown tool window.
unsafe extern "system" fn capture_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_INPUT => {
            if let Some(report) = read_raw_input(lparam) {
                let now = tick_now();
                HOOK_STATE.with(|cell| {
                    if let Ok(mut borrow) = cell.try_borrow_mut() {
                        if let Some(state) = borrow.as_mut() {
                            if matches!(
                                report,
                                ParsedRawInput::Keyboard {
                                    has_real_device: true
                                }
                            ) {
                                // Use the report time so a delayed message pump cannot
                                // make an old keyboard report look like new missed input.
                                let tick = unsafe { GetMessageTime() } as u32;
                                state
                                    .control
                                    .last_raw_kbd_tick
                                    .store(tick, Ordering::Relaxed);
                            } else {
                                state.raw_input.record(report, now);
                            }
                        }
                    }
                });
            }
            // SAFETY: Win32 requires calling `DefWindowProcW` for `WM_INPUT` cleanup.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // SAFETY: Post to this capture thread's main loop.
            let tid = unsafe { GetCurrentThreadId() };
            let _ = unsafe { PostThreadMessageW(tid, WM_SEAM_REASSERT_GRAB, WPARAM(1), LPARAM(0)) };
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            match wparam.0 as u32 {
                PBT_APMSUSPEND => environment_change(InputBlock::System, true),
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => {
                    environment_change(InputBlock::System, false);
                }
                PBT_POWERSETTINGCHANGE if lparam.0 != 0 => {
                    // lParam is valid only during this notification.
                    let setting = unsafe { &*(lparam.0 as *const POWERBROADCAST_SETTING) };
                    if setting.PowerSetting == GUID_SESSION_DISPLAY_STATUS && setting.DataLength == 4 {
                        let mode = setting.Data[0];
                        environment_change(InputBlock::Display, mode == 0);
                    }
                }
                _ => {}
            }
            LRESULT(1)
        }
        WM_WTSSESSION_CHANGE => {
            match wparam.0 as u32 {
                WTS_CONSOLE_DISCONNECT | WTS_REMOTE_DISCONNECT => environment_change(InputBlock::Session, true),
                WTS_CONSOLE_CONNECT | WTS_REMOTE_CONNECT => environment_change(InputBlock::Session, false),
                WTS_SESSION_LOCK => environment_change(InputBlock::Lock, true),
                WTS_SESSION_UNLOCK => environment_change(InputBlock::Lock, false),
                _ => {}
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == SCROLL_END_TIMER_ID => {
            let now = tick_now();
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                let mut timer_act = ScrollTimerAction::Cancel;
                HOOK_STATE.with(|cell| {
                    if let Ok(mut borrow) = cell.try_borrow_mut() {
                        if let Some(state) = borrow.as_mut() {
                            timer_act = state.on_trackpad_scroll_timer(now);
                        }
                    }
                });
                apply_scroll_timer(Some(hwnd), timer_act);
            }));
            if outcome.is_err() {
                recover_from_sink_panic();
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == RECOVERY_REASSERT_TIMER_ID => {
            // SAFETY: One-shot follow-up timer owned by this thread.
            let _ = unsafe { KillTimer(Some(hwnd), RECOVERY_REASSERT_TIMER_ID) };
            let tid = unsafe { GetCurrentThreadId() };
            let _ = unsafe { PostThreadMessageW(tid, WM_SEAM_REASSERT_GRAB, WPARAM(1), LPARAM(0)) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// Shared panic recovery handler used by hook and timer callbacks: immediately releases any grab,
/// hides the shield, and prevents trapping local input.
fn recover_from_sink_panic() {
    cursor::emergency_restore_cursor_and_clip();
    HOOK_STATE.with(|cell| {
        if let Ok(borrow) = cell.try_borrow() {
            if let Some(state) = borrow.as_ref() {
                state.control.desired_grab.store(false, Ordering::Release);
                crate::warp::end_gap();
                state.control.grab_gen.fetch_add(1, Ordering::AcqRel);
                state
                    .control
                    .emergency_released
                    .store(true, Ordering::Release);
                state.control.shield.hide();
            }
        }
    });
}

/// Install both `WH_MOUSE_LL` and `WH_KEYBOARD_LL` hooks on the current thread.
fn install_hooks() -> Result<(HHOOK, HHOOK)> {
    // SAFETY: `low_level_mouse_proc` and `low_level_keyboard_proc` are valid `HOOKPROC`
    // callbacks; for `WH_*_LL` hooks `hmod` may be `None` and `dwThreadId` must be `0`.
    let mouse_hook = unsafe { SetWindowsHookExW(WH_MOUSE_LL, Some(low_level_mouse_proc), None, 0) }
        .map_err(|e| anyhow!("SetWindowsHookExW(WH_MOUSE_LL) failed: {e}"))?;

    let kbd_hook = match unsafe {
        SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0)
    } {
        Ok(h) => h,
        Err(e) => {
            // SAFETY: Roll back the mouse hook we just installed.
            let _ = unsafe { UnhookWindowsHookEx(mouse_hook) };
            return Err(anyhow!("SetWindowsHookExW(WH_KEYBOARD_LL) failed: {e}"));
        }
    };

    Ok((mouse_hook, kbd_hook))
}

fn uninstall_hooks(mouse_hook: &mut Option<HHOOK>, kbd_hook: &mut Option<HHOOK>) {
    if let Some(h) = mouse_hook.take() {
        // SAFETY: `h` was returned by `SetWindowsHookExW` on this thread.
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
    if let Some(h) = kbd_hook.take() {
        // SAFETY: `h` was returned by `SetWindowsHookExW` on this thread.
        let _ = unsafe { UnhookWindowsHookEx(h) };
    }
}

/// `WH_MOUSE_LL` callback — executes synchronously on the capture thread.
unsafe extern "system" fn low_level_mouse_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode < HC_ACTION as i32 {
        // SAFETY: Win32 contract requires calling `CallNextHookEx` when `ncode < 0`.
        return unsafe { CallNextHookEx(None, ncode, wparam, lparam) };
    }

    if IN_REPARK.get() {
        return LRESULT(1);
    }

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: For `WH_MOUSE_LL` with `ncode == HC_ACTION`, `lparam` points to a valid
        // `MSLLHOOKSTRUCT` for the duration of the callback.
        let info = unsafe { *(lparam.0 as *const MSLLHOOKSTRUCT) };
        let msg = wparam.0 as u32;
        let is_seam_magic = info.dwExtraInfo == SEAM_MAGIC as usize;
        let is_injected = (info.flags & LLMHF_INJECTED_MASK) != 0;

        // Deferred actions executed after dropping the `HOOK_STATE` `RefCell` borrow.
        let mut need_repark: Option<POINT> = None;
        let mut scroll_timer_action = ScrollTimerAction::None;
        let mut capture_hwnd: Option<HWND> = None;

        let suppress = HOOK_STATE.with(|cell| {
            let Ok(mut borrow) = cell.try_borrow_mut() else {
                // If `Inject::move_abs` (`WarpLocal`) ever re-entered synchronously while `sink`
                // held `HOOK_STATE`, record the warp point so the outer frame anchors to it.
                if is_seam_magic && msg == WM_MOUSEMOVE {
                    PENDING_WARP_PHYS.set(Some(info.pt));
                }
                return false;
            };
            let Some(state) = borrow.as_mut() else {
                return false;
            };

            capture_hwnd = state.capture_hwnd;

            let now = tick_now();
            state.control.last_hook_tick.store(now, Ordering::Relaxed);

            // Drain any synchronously recorded warp point before processing this event.
            if let Some(warp_pt) = PENDING_WARP_PHYS.take() {
                if !state.is_parked_for_current_grab() {
                    state.note_placement(warp_pt);
                }
            }

            if msg == WM_MOUSEMOVE {
                let generation = state.control.grab_gen.load(Ordering::Acquire);
                if !is_seam_magic && !is_injected && state.is_effectively_grabbed() {
                    crate::warp::grabbed_move(generation, std::time::Instant::now());
                }
                let cur_os_pt = if !is_seam_magic && state.is_parked_for_current_grab() {
                    current_cursor_pos()
                } else {
                    None
                };
                let (suppress, repark) =
                    state.process_mouse_move_ex(info.pt, cur_os_pt, is_seam_magic, is_injected, now);
                // Drain again in case `sink` triggered a synchronous re-entrant `WarpLocal`.
                if let Some(warp_pt) = PENDING_WARP_PHYS.take() {
                    if !state.is_parked_for_current_grab() {
                        state.note_placement(warp_pt);
                    }
                }
                need_repark = repark;
                return suppress;
            }

            // Always bypass our own synthetic `SendInput` button/wheel events to avoid feedback.
            if is_seam_magic {
                return false;
            }

            let grabbed = state.is_effectively_grabbed();
            match msg {
                WM_LBUTTONDOWN => state.process_mouse_button_ex(Button::Left, true, is_injected),
                WM_LBUTTONUP => state.process_mouse_button_ex(Button::Left, false, is_injected),
                WM_RBUTTONDOWN => state.process_mouse_button_ex(Button::Right, true, is_injected),
                WM_RBUTTONUP => state.process_mouse_button_ex(Button::Right, false, is_injected),
                WM_MBUTTONDOWN => state.process_mouse_button_ex(Button::Middle, true, is_injected),
                WM_MBUTTONUP => state.process_mouse_button_ex(Button::Middle, false, is_injected),
                WM_XBUTTONDOWN | WM_XBUTTONUP => {
                    let xbtn = ((info.mouseData >> 16) & 0xFFFF) as u16;
                    let down = msg == WM_XBUTTONDOWN;
                    match xbtn {
                        XBUTTON1 => state.process_mouse_button_ex(Button::Back, down, is_injected),
                        XBUTTON2 => {
                            state.process_mouse_button_ex(Button::Forward, down, is_injected)
                        }
                        _ => state.passthrough.handle_unknown_xbutton(down, grabbed),
                    }
                }
                WM_MOUSEWHEEL => {
                    let delta = ((info.mouseData >> 16) as u16) as i16;
                    let (suppress, act) = state.process_wheel_event_ex(0, delta, now, is_injected);
                    scroll_timer_action = act;
                    suppress
                }
                WM_MOUSEHWHEEL => {
                    let delta = ((info.mouseData >> 16) as u16) as i16;
                    let (suppress, act) = state.process_wheel_event_ex(delta, 0, now, is_injected);
                    scroll_timer_action = act;
                    suppress
                }
                _ => grabbed,
            }
        });

        apply_scroll_timer(capture_hwnd, scroll_timer_action);

        if need_repark.is_some() {
            HOOK_STATE.with(|cell| {
                if let Some(state) = cell.borrow().as_ref() {
                    state.apply_park(true, false);
                }
            });
        }

        suppress
    }));

    match outcome {
        Ok(true) => LRESULT(1),
        Ok(false) => {
            // SAFETY: Pass non-suppressed event down the hook chain.
            unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
        }
        Err(_) => {
            recover_from_sink_panic();
            // SAFETY: Pass event through after panic recovery.
            unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
        }
    }
}

/// Convert `KBDLLHOOKSTRUCT` into a USB HID Usage Page `0x07` key code.
#[inline]
fn decode_kbd_hid(info: &KBDLLHOOKSTRUCT) -> Option<u16> {
    // Ignore Windows's synthetic AltGr Left-Control prefix (`0x021D`).
    if info.scanCode == ALTGR_FAKE_LCTRL_SCAN {
        return None;
    }

    if info.scanCode != 0 {
        let mut sc = WinScancode::from_packed(info.scanCode as u16);
        sc.extended |= (info.flags.0 & LLKHF_EXTENDED.0) != 0;
        if let Some(usage) = win_scancode_to_hid(sc) {
            return Some(usage);
        }
    }

    // Fallback for keyboards/drivers that leave `scanCode == 0` (e.g. certain media keys).
    if info.vkCode != 0 {
        // SAFETY: `MapVirtualKeyW` translates a virtual-key code into an extended scan code.
        let mapped = unsafe { MapVirtualKeyW(info.vkCode, MAPVK_VK_TO_VSC_EX) };
        if mapped != 0 {
            let sc = WinScancode::from_packed(mapped as u16);
            return win_scancode_to_hid(sc);
        }
    }

    None
}

/// `WH_KEYBOARD_LL` callback — executes synchronously on the capture thread.
unsafe extern "system" fn low_level_keyboard_proc(
    ncode: i32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if ncode < HC_ACTION as i32 {
        // SAFETY: Win32 contract requires calling `CallNextHookEx` when `ncode < 0`.
        return unsafe { CallNextHookEx(None, ncode, wparam, lparam) };
    }

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: For `WH_KEYBOARD_LL` with `ncode == HC_ACTION`, `lparam` points to a valid
        // `KBDLLHOOKSTRUCT` for the duration of the callback.
        let info = unsafe { *(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let msg = wparam.0 as u32;

        let down = match msg {
            WM_KEYDOWN | WM_SYSKEYDOWN => true,
            WM_KEYUP | WM_SYSKEYUP => false,
            _ => return false,
        };

        HOOK_STATE.with(|cell| {
            let Ok(mut borrow) = cell.try_borrow_mut() else {
                return false;
            };
            let Some(state) = borrow.as_mut() else {
                return false;
            };

            let now = tick_now();
            state.control.last_hook_tick.store(now, Ordering::Relaxed);
            // Always bypass our own `SendInput`-injected keystrokes to avoid feedback loops.
            if info.dwExtraInfo == SEAM_MAGIC as usize {
                return false;
            }

            let is_injected = (info.flags.0 & LLKHF_INJECTED_MASK) != 0;
            if !is_injected {
                state
                    .control
                    .last_kbd_hook_tick
                    .store(info.time, Ordering::Relaxed);
            }

            let usage = decode_kbd_hid(&info);
            // Query `GetAsyncKeyState` only when physical Escape is pressed while grabbed so normal
            // typing performs zero extra syscalls and injected keys can never trigger emergency release.
            let async_mods = if !is_injected
                && down
                && usage == Some(hid::KEY_ESCAPE)
                && state.is_effectively_grabbed()
            {
                query_async_mods()
            } else {
                0
            };

            let (suppress, _) = state.process_key_event_ex(
                usage,
                info.scanCode,
                info.vkCode,
                down,
                async_mods,
                is_injected,
            );
            suppress
        })
    }));

    match outcome {
        Ok(true) => LRESULT(1),
        Ok(false) => {
            // SAFETY: Pass non-suppressed event down the hook chain.
            unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
        }
        Err(_) => {
            recover_from_sink_panic();
            // SAFETY: Pass event through after panic recovery.
            unsafe { CallNextHookEx(None, ncode, wparam, lparam) }
        }
    }
}

fn session_locked() -> Option<bool> {
    use windows::Win32::System::RemoteDesktop::{
        WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSINFOEXW,
        WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK,
    };
    let mut data = windows::core::PWSTR::null();
    let mut len = 0;
    // WTS owns the allocation until WTSFreeMemory. Only level one has SessionFlags.
    unsafe {
        WTSQuerySessionInformationW(
            None,
            WTS_CURRENT_SESSION,
            WTSSessionInfoEx,
            &mut data,
            &mut len,
        )
        .ok()?;
        let info = data.0.cast::<WTSINFOEXW>();
        let locked =
            if !info.is_null() && len as usize >= size_of::<WTSINFOEXW>() && (*info).Level == 1 {
                match (*info).Data.WTSInfoExLevel1.SessionFlags as u32 {
                    WTS_SESSIONSTATE_LOCK => Some(true),
                    WTS_SESSIONSTATE_UNLOCK => Some(false),
                    _ => None,
                }
            } else {
                None
            };
        WTSFreeMemory(data.0.cast());
        locked
    }
}

fn environment_change(reason: InputBlock, blocked: bool) {
    let changed = HOOK_STATE.with(|cell| {
        let borrow = cell.borrow();
        let state = borrow.as_ref()?;
        let bit = reason as u8;
        let previous = if blocked {
            state.control.blocks.fetch_or(bit, Ordering::AcqRel)
        } else {
            state.control.blocks.fetch_and(!bit, Ordering::AcqRel)
        };
        if (previous & bit != 0) == blocked {
            // A resume broadcast can be the first event delivered to this process.
            if (reason == InputBlock::System || reason == InputBlock::Lock) && !blocked {
                if let Some(sink) = state.control.environment.get() { sink(reason, false); }
            }
            return None;
        }
        if blocked {
            state.control.desired_grab.store(false, Ordering::Release);
            crate::warp::end_gap();
        }
        if let Some(sink) = state.control.environment.get() { sink(reason, blocked); }
        Some(state.control.blocks.load(Ordering::Acquire) != 0)
    });
    if let Some(suspended) = changed {
        let message = if suspended { WM_SEAM_SESSION_SUSPEND } else { WM_SEAM_RECOVER_ENV };
        unsafe { let _ = PostThreadMessageW(GetCurrentThreadId(), message, WPARAM(0), LPARAM(0)); }
    }
}

/// Guard ensuring hooks, timers, Raw Input, WTS notifications, hidden window, cursor state, and
/// thread-local state are always cleaned up on thread exit.
struct HookThreadGuard {
    mouse_hook: Option<HHOOK>,
    kbd_hook: Option<HHOOK>,
    watchdog_timer_id: usize,
    capture_hwnd: Option<HWND>,
    raw_input_registered: bool,
    wts_registered: bool,
    display_notification: Option<HPOWERNOTIFY>,
    control: Arc<SharedCaptureControl>,
}

impl Drop for HookThreadGuard {
    fn drop(&mut self) {
        if self.watchdog_timer_id != 0 {
            // SAFETY: `watchdog_timer_id` was created by `SetTimer(None, 0, ...)` on this thread.
            let _ = unsafe { KillTimer(None, self.watchdog_timer_id) };
        }
        if let Some(hwnd) = self.capture_hwnd {
            // SAFETY: `hwnd` is owned by this thread.
            let _ = unsafe { KillTimer(Some(hwnd), SCROLL_END_TIMER_ID) };
            let _ = unsafe { KillTimer(Some(hwnd), RECOVERY_REASSERT_TIMER_ID) };
        }
        uninstall_hooks(&mut self.mouse_hook, &mut self.kbd_hook);
        if self.raw_input_registered {
            unregister_raw_input();
        }
        if let Some(handle) = self.display_notification.take() {
            let _ = unsafe { UnregisterPowerSettingNotification(handle) };
        }
        if self.wts_registered {
            if let Some(hwnd) = self.capture_hwnd {
                // SAFETY: Paired with `WTSRegisterSessionNotification` on this window.
                let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
            }
        }
        if let Some(hwnd) = self.capture_hwnd.take() {
            // SAFETY: `hwnd` was created on this thread.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
        HOOK_STATE.with(|cell| {
            if let Ok(mut borrow) = cell.try_borrow_mut() {
                if let Some(mut state) = borrow.take() {
                    let _ = state.exit_grab(false);
                }
            }
        });
        PENDING_WARP_PHYS.set(None);
        cursor::emergency_restore_cursor_and_clip();
        self.control.running.store(false, Ordering::Release);
        self.control.hook_thread_id.store(0, Ordering::Release);
    }
}

fn missed_hook_input(now: u32, input: u32, hook: u32, threshold: u32) -> bool {
    let input_age = now.wrapping_sub(input);
    let lag = input.wrapping_sub(hook) as i32;
    input_age < WATCHDOG_RECENT_INPUT_WINDOW_MS && lag > threshold as i32
}

/// Reinstall both low-level hooks and update `last_hook_tick`.
fn reinstall_hooks_now(
    guard: &mut HookThreadGuard,
    control: &SharedCaptureControl,
    last_reinstall_tick: &mut u32,
    reason: &str,
) {
    match install_hooks() {
        Ok((new_mouse, new_kbd)) => {
            uninstall_hooks(&mut guard.mouse_hook, &mut guard.kbd_hook);
            guard.mouse_hook = Some(new_mouse);
            guard.kbd_hook = Some(new_kbd);
            let t = tick_now();
            control.last_hook_tick.store(t, Ordering::Relaxed);
            control.last_kbd_hook_tick.store(t, Ordering::Relaxed);
            control.last_raw_kbd_tick.store(t, Ordering::Relaxed);
            *last_reinstall_tick = t;
            tracing::debug!(reason, "Reinstalled Windows low-level input hooks");
        }
        Err(err) => {
            tracing::error!(error = %err, reason, "Failed to reinstall low-level hooks");
            *last_reinstall_tick = tick_now();
        }
    }
}

/// Entry point of the dedicated high-priority capture thread.
fn run_capture_thread(
    sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>,
    control: Arc<SharedCaptureControl>,
    display_cache: Arc<DisplayCache>,
    ready_tx: mpsc::SyncSender<Result<()>>,
) {
    // Elevate thread priority to minimize hook callback jitter.
    // SAFETY: `GetCurrentThread` returns a valid pseudo-handle for this thread.
    if let Err(err) = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) }
    {
        tracing::warn!(error = %err, "Failed to set capture thread priority to TIME_CRITICAL");
    }

    // Force Windows to create this thread's message queue before publishing `hook_thread_id`.
    let mut dummy_msg = MSG::default();
    // SAFETY: `PeekMessageW` with `PM_NOREMOVE` ensures a message queue exists for `PostThreadMessageW`.
    let _ = unsafe { PeekMessageW(&mut dummy_msg, None, 0, 0, PM_NOREMOVE) };

    let capture_hwnd = create_capture_hidden_window();
    let raw_input_registered = capture_hwnd.is_some_and(register_raw_input);
    let wts_registered = capture_hwnd.is_some_and(|hwnd| {
        // SAFETY: `hwnd` is a valid top-level window owned by this thread.
        unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) }.is_ok()
    });

    let initial_snap = display_cache.snapshot();
    let initial_gen = display_cache.generation();
    let last_clamped_phys =
        current_cursor_pos().map(|pt| initial_snap.clamp_phys_point(pt).0);

    let now = tick_now();
    control.last_hook_tick.store(now, Ordering::Relaxed);
    control.last_kbd_hook_tick.store(now, Ordering::Relaxed);
    control.last_raw_kbd_tick.store(now, Ordering::Relaxed);

    HOOK_STATE.with(|cell| {
        *cell.borrow_mut() = Some(HookState {
            sink,
            control: Arc::clone(&control),
            display_cache: Arc::clone(&display_cache),
            cached_gen: initial_gen,
            cached_snap: initial_snap,
            capture_hwnd,
            grab_active: false,
            active_grab_gen: 0,
            park_pt: POINT::default(),
            park_scale: 1.0,
            park_logical: (0.0, 0.0),
            pre_grab_pt: None,
            last_repark_from: None,
            last_repark_tick: 0,
            repark_probe: false,
            released_park: None,
            released_tick: 0,
            release_noted: false,
            release_placed: false,
            release_probe: false,
            last_hand: None,
            last_clamped_phys,
            held_mods: 0,
            passthrough: PassthroughTracker::default(),
            raw_input: RawInputTracker::default(),
            scroll_synth: TrackpadScrollSynthesizer::default(),
        });
    });

    let (mouse_hook, kbd_hook) = match install_hooks() {
        Ok(pair) => pair,
        Err(err) => {
            if raw_input_registered {
                unregister_raw_input();
            }
            if wts_registered {
                if let Some(hwnd) = capture_hwnd {
                    let _ = unsafe { WTSUnRegisterSessionNotification(hwnd) };
                }
            }
            if let Some(hwnd) = capture_hwnd {
                let _ = unsafe { DestroyWindow(hwnd) };
            }
            HOOK_STATE.with(|cell| {
                *cell.borrow_mut() = None;
            });
            let _ = ready_tx.send(Err(err));
            return;
        }
    };

    // Start the periodic watchdog timer to detect silent hook removal (`LowLevelHooksTimeout`),
    // UAC secure desktop switches, cursor drift, and shield Z-order loss.
    // SAFETY: Thread timer (`hwnd = None`) delivers `WM_TIMER` messages to this thread's loop.
    let watchdog_timer_id = unsafe { SetTimer(None, 0, WATCHDOG_INTERVAL_MS, None) };

    // SAFETY: `GetCurrentThreadId` has no preconditions.
    let tid = unsafe { GetCurrentThreadId() };
    control.hook_thread_id.store(tid, Ordering::Release);
    control.running.store(true, Ordering::Release);

    let mut guard = HookThreadGuard {
        mouse_hook: Some(mouse_hook),
        kbd_hook: Some(kbd_hook),
        watchdog_timer_id,
        capture_hwnd,
        raw_input_registered,
        wts_registered,
        display_notification: capture_hwnd.and_then(|hwnd| unsafe {
            RegisterPowerSettingNotification(windows::Win32::Foundation::HANDLE(hwnd.0), &GUID_SESSION_DISPLAY_STATUS, DEVICE_NOTIFY_WINDOW_HANDLE).ok()
        }),
        control: Arc::clone(&control),
    };

    let _ = ready_tx.send(Ok(()));

    // Apply grab immediately if `set_grab(true)` was requested before `start()` completed.
    if control.desired_grab.load(Ordering::Acquire) {
        HOOK_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                state.enter_grab();
            }
        });
    }

    let mut last_reinstall_tick = now;
    let mut desktop_tracker = DesktopSwitchTracker::default();
    {
        use windows::Win32::System::RemoteDesktop::{
            WTSConnectState, WTSDisconnected, WTSFreeMemory, WTSQuerySessionInformationW, WTS_CURRENT_SESSION,
        };
        let mut data = windows::core::PWSTR::null();
        let mut len = 0;
        if unsafe { WTSQuerySessionInformationW(None, WTS_CURRENT_SESSION, WTSConnectState, &mut data, &mut len) }.is_ok() {
            if len >= 4 && !data.is_null() {
                let disconnected = unsafe { data.0.cast::<i32>().read_unaligned() } == WTSDisconnected.0;
                environment_change(InputBlock::Session, disconnected);
            }
            unsafe { WTSFreeMemory(data.0.cast()); }
        }
    }
    if session_locked() == Some(true) { environment_change(InputBlock::Lock, true); }
    let mut watchdog_tick = tick_now();
    let mut previous_default = is_input_desktop_default();
    let _ = desktop_tracker.observe(previous_default);
    if !previous_default { environment_change(InputBlock::Desktop, true); }
    let mut msg = MSG::default();

    // Helper closure for full environment recovery (wake / unlock / fast user switch / UAC return).
    let recover_environment = |guard: &mut HookThreadGuard,
                               last_reinstall_tick: &mut u32,
                               reason: &str| {
        reinstall_hooks_now(guard, &control, last_reinstall_tick, reason);
        let fresh_snap = display_cache.refresh();
        let mut timer_act = ScrollTimerAction::None;
        let mut parked = false;
        HOOK_STATE.with(|cell| {
            if let Some(state) = cell.borrow_mut().as_mut() {
                let (act, park) = state.prepare_environment_recovery(Some(fresh_snap));
                timer_act = act;
                if park.is_some() {
                    state.apply_park(true, true);
                    parked = true;
                }
            }
        });
        apply_scroll_timer(guard.capture_hwnd, timer_act);
        if parked {
            arm_recovery_followup_timer(guard.capture_hwnd);
        }
    };

    // SAFETY: Standard Win32 `GetMessageW` pump for this dedicated capture thread.
    while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
        match msg.message {
            WM_SEAM_SET_GRAB => {
                let want_grab = control.desired_grab.load(Ordering::Acquire)
                    && !control.emergency_released.load(Ordering::Acquire);
                let mut timer_act = ScrollTimerAction::None;
                HOOK_STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        if want_grab {
                            state.enter_grab();
                        } else {
                            timer_act = state.exit_grab(false);
                        }
                    }
                });
                apply_scroll_timer(guard.capture_hwnd, timer_act);
            }
            WM_SEAM_REASSERT_GRAB => {
                if msg.wParam.0 != 0 {
                    let _ = display_cache.refresh();
                }
                HOOK_STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        let _ = state.ensure_fresh_displays();
                        if state.is_effectively_grabbed() {
                            let current_gen = state.control.grab_gen.load(Ordering::Acquire);
                            let old_park = current_cursor_pos().unwrap_or(state.park_pt);
                            state.recompute_park_point(state.park_pt);
                            state.note_repark(old_park, tick_now());
                            state.release_noted = false;
                            state.release_placed = false;
                            state.release_probe = false;
                            state.released_park = None;
                            state.grab_active = true;
                            state.active_grab_gen = current_gen;
                            state.apply_park(true, true);
                        }
                    }
                });
            }
            WM_SEAM_SESSION_SUSPEND if control.blocks.load(Ordering::Acquire) != 0 => {
                let mut timer_act = ScrollTimerAction::None;
                HOOK_STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        timer_act = state.on_session_suspend();
                    }
                });
                apply_scroll_timer(guard.capture_hwnd, timer_act);
            }
            WM_SEAM_RECOVER_ENV if control.blocks.load(Ordering::Acquire) == 0 => {
                recover_environment(&mut guard, &mut last_reinstall_tick, "power-or-session");
            }
            WM_SEAM_STOP | WM_QUIT => {
                break;
            }
            WM_TIMER if msg.hwnd.0.is_null() && watchdog_timer_id != 0 && msg.wParam.0 == watchdog_timer_id => {
                let now = tick_now();
                if now.wrapping_sub(watchdog_tick) >= 7000 && control.blocks.load(Ordering::Acquire) & InputBlock::System as u8 != 0 {
                    environment_change(InputBlock::System, false);
                }
                watchdog_tick = now;
                // 1. Detect return from a UAC secure desktop / Winlogon desktop.
                let on_default_desktop = is_input_desktop_default();
                if previous_default != on_default_desktop {
                    previous_default = on_default_desktop;
                    environment_change(InputBlock::Desktop, !on_default_desktop);
                }
                if desktop_tracker.observe(on_default_desktop) {
                    tracing::info!(
                        "Returned from UAC/secure desktop; reinstalling hooks and re-asserting grab"
                    );
                    // The desktop transition posted WM_SEAM_RECOVER_ENV above.
                    continue;
                }

                if !on_default_desktop || control.blocks.load(Ordering::Acquire) & InputBlock::Lock as u8 != 0 {
                    let was_locked = control.blocks.load(Ordering::Acquire) & InputBlock::Lock as u8 != 0;
                    if let Some(locked) = session_locked().filter(|locked| *locked != was_locked) {
                        environment_change(InputBlock::Lock, locked);
                    }
                }
                if !on_default_desktop {
                    continue;
                }

                // 2. Keep display snapshot fresh, cursor parked, and shield topmost while grabbed
                //    (heals if another app moved the cursor or stole Z-order during a long grab).
                HOOK_STATE.with(|cell| {
                    if let Some(state) = cell.borrow_mut().as_mut() {
                        let _ = state.ensure_fresh_displays();
                        if state.is_parked_for_current_grab() {
                            let mut drifted = false;
                            if let Some(cur) = current_cursor_pos() {
                                if cur.x != state.park_pt.x || cur.y != state.park_pt.y {
                                    state.note_repark(cur, tick_now());
                                    drifted = true;
                                }
                            }
                            state.apply_park(drifted, true);
                        }
                    }
                });

                // Mouse callbacks can keep last_hook_tick current after Windows silently removes
                // just WH_KEYBOARD_LL. Compare the independent keyboard timestamps first.
                let now = tick_now();
                if now.wrapping_sub(last_reinstall_tick) < WATCHDOG_REINSTALL_COOLDOWN_MS {
                    continue;
                }
                if missed_hook_input(
                    now,
                    control.last_raw_kbd_tick.load(Ordering::Relaxed),
                    control.last_kbd_hook_tick.load(Ordering::Relaxed),
                    WATCHDOG_KBD_MISS_MS,
                ) {
                    tracing::warn!("Keyboard hook missed physical input; reinstalling hooks");
                    reinstall_hooks_now(
                        &mut guard,
                        &control,
                        &mut last_reinstall_tick,
                        "watchdog-keyboard",
                    );
                    continue;
                }

                let mut lii = LASTINPUTINFO {
                    cbSize: size_of::<LASTINPUTINFO>() as u32,
                    dwTime: 0,
                };
                // SAFETY: `lii.cbSize` is initialized to the struct size.
                if unsafe { GetLastInputInfo(&mut lii) }.as_bool()
                    && missed_hook_input(
                        now,
                        lii.dwTime,
                        control.last_hook_tick.load(Ordering::Relaxed),
                        WATCHDOG_STALE_MS,
                    )
                {
                    tracing::warn!(
                        "Low-level hook watchdog detected missed input; reinstalling hooks"
                    );
                    reinstall_hooks_now(
                        &mut guard,
                        &control,
                        &mut last_reinstall_tick,
                        "watchdog-timeout",
                    );
                }
            }
            _ => {
                // SAFETY: Standard Win32 message dispatch (routes `WM_INPUT`, `WM_DISPLAYCHANGE`,
                // `WM_POWERBROADCAST`, `WM_WTSSESSION_CHANGE`, and window timers to
                // `capture_wnd_proc`).
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    // `guard` drop runs here: removes hooks, unregisters Raw Input & WTS, destroys hidden window,
    // restores cursor/shield, clears thread-local state.
    drop(guard);
}

/// Windows implementation of [`Capture`].
pub(crate) struct WindowsCapture {
    display_cache: Arc<DisplayCache>,
    control: Arc<SharedCaptureControl>,
    shield: Option<CursorShield>,
    thread: Option<JoinHandle<()>>,
}

impl WindowsCapture {
    pub fn new(display_cache: Arc<DisplayCache>) -> Self {
        Self {
            display_cache,
            control: Arc::new(SharedCaptureControl::new()),
            shield: None,
            thread: None,
        }
    }
}

impl Capture for WindowsCapture {
    fn watch_environment(&mut self, sink: EnvironmentSink) {
        let _ = self.control.environment.set(sink);
    }

    fn note_activity(&self) {
        unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED); }
    }

    fn start(&mut self, sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>) -> Result<()> {
        if self.thread.is_some() || self.shield.is_some() {
            self.stop();
        }

        self.control.desired_grab.store(false, Ordering::Release);
        crate::warp::end_gap();
        self.control
            .emergency_released
            .store(false, Ordering::Release);

        // Start the dedicated cursor-shield UI thread first so the hidden shield window is ready
        // before any crossing can occur, and all window show/hide work stays off the hook thread.
        let mut shield = CursorShield::start(self.control.shield.clone());
        if shield.is_none() {
            tracing::warn!("Cursor shield UI thread failed to start; cursor hiding degraded");
        }

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<()>>(1);
        let control = Arc::clone(&self.control);
        let display_cache = Arc::clone(&self.display_cache);

        let handle = match thread::Builder::new()
            .name("seam-win-capture".into())
            .spawn(move || run_capture_thread(sink, control, display_cache, ready_tx))
        {
            Ok(h) => h,
            Err(e) => {
                if let Some(mut s) = shield.take() {
                    s.stop();
                }
                return Err(anyhow!("failed to spawn capture thread: {e}"));
            }
        };

        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.shield = shield;
                self.thread = Some(handle);
                Ok(())
            }
            Ok(Err(err)) => {
                let _ = handle.join();
                if let Some(mut s) = shield.take() {
                    s.stop();
                }
                self.control.desired_grab.store(false, Ordering::Release);
                crate::warp::end_gap();
                cursor::emergency_restore_cursor_and_clip();
                Err(err)
            }
            Err(_) => {
                let _ = handle.join();
                if let Some(mut s) = shield.take() {
                    s.stop();
                }
                self.control.desired_grab.store(false, Ordering::Release);
                crate::warp::end_gap();
                cursor::emergency_restore_cursor_and_clip();
                Err(anyhow!("capture thread exited before completing startup"))
            }
        }
    }

    fn set_grab(&self, grab: bool) {
        // Order the last physical park before ungrab returns to the injection
        // thread. The hook never holds this guard while calling the input sink.
        let _guard = self.control.cursor_effect.lock().unwrap_or_else(|e| e.into_inner());
        if grab {
            let running = self.control.running.load(Ordering::Acquire);
            let tid = self.control.hook_thread_id.load(Ordering::Acquire);
            if !running || tid == 0 || self.control.blocks.load(Ordering::Acquire) != 0 {
                tracing::warn!(
                    "Refusing WindowsCapture::set_grab(true): capture hooks are not running"
                );
                return;
            }
            self.control
                .emergency_released
                .store(false, Ordering::Release);
            self.control.desired_grab.store(true, Ordering::Release);
            let grab_gen = self.control.grab_gen.fetch_add(1, Ordering::AcqRel) + 1;
            crate::warp::begin_gap(grab_gen);
            if crate::trace_focus_enabled() {
                let cur = current_cursor_pos();
                tracing::info!(
                    target: "seam_focus",
                    grab = true,
                    grab_gen,
                    cur_px = cur.map(|p| p.x),
                    cur_py = cur.map(|p| p.y),
                    "windows capture set_grab"
                );
            }
            // SAFETY: `tid` is the active capture thread with an initialized message queue.
            let _ = unsafe {
                PostThreadMessageW(tid, WM_SEAM_SET_GRAB, WPARAM(1), LPARAM(0))
            };
            return;
        }

        self.control.desired_grab.store(false, Ordering::Release);
        crate::warp::end_gap();
        let grab_gen = self.control.grab_gen.fetch_add(1, Ordering::AcqRel) + 1;
        drop(_guard);
        if crate::trace_focus_enabled() {
            let cur = current_cursor_pos();
            tracing::info!(
                target: "seam_focus",
                grab = false,
                grab_gen,
                cur_px = cur.map(|p| p.x),
                cur_py = cur.map(|p| p.y),
                "windows capture set_grab"
            );
        }
        // Release any stale cursor clip synchronously and hide shield asynchronously before
        // returning so an immediate subsequent `Inject::move_abs` (`WarpLocal`) is never
        // affected and the cursor becomes visible immediately.
        cursor::unclip_cursor();
        self.control.shield.hide();

        let tid = self.control.hook_thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: `tid` is the active capture thread with an initialized message queue.
            let _ = unsafe { PostThreadMessageW(tid, WM_SEAM_SET_GRAB, WPARAM(0), LPARAM(0)) };
        } else {
            cursor::emergency_restore_cursor_and_clip();
        }
    }

    fn stop(&mut self) {
        self.control.desired_grab.store(false, Ordering::Release);
        crate::warp::end_gap();
        self.control.grab_gen.fetch_add(1, Ordering::AcqRel);
        self.control.shield.hide();

        let tid = self.control.hook_thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: Posting `WM_SEAM_STOP` wakes the capture thread's `GetMessageW` loop to
            // exit cleanly.
            let _ = unsafe { PostThreadMessageW(tid, WM_SEAM_STOP, WPARAM(0), LPARAM(0)) };
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        if let Some(mut shield) = self.shield.take() {
            shield.stop();
        }
        cursor::emergency_restore_cursor_and_clip();
    }

    fn is_active(&self) -> bool {
        self.control.running.load(Ordering::Acquire)
            && self.control.hook_thread_id.load(Ordering::Acquire) != 0
    }
}

impl Drop for WindowsCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use seam_proto::{DisplayInfo, MomentumPhase, PointerDevice, ScrollEvent, ScrollPhase};
    use windows::Win32::UI::WindowsAndMessaging::KBDLLHOOKSTRUCT_FLAGS;

    use crate::windows::displays::{compute_logical_layout, WindowsDisplay};
    use crate::windows::raw_input::{ParsedRawInput, TRACKPAD_SCROLL_IDLE_MS};

    fn mk_single_1080p_snap() -> Arc<DisplaySnapshot> {
        let mut disps = vec![WindowsDisplay {
            info: DisplayInfo {
                id: 1,
                name: "Primary".into(),
                local_x: 0,
                local_y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                primary: true,
            },
            phys_left: 0,
            phys_top: 0,
            phys_right: 1920,
            phys_bottom: 1080,
            gdi_name: r"\\.\DISPLAY1".into(),
            device_id: "TEST_1".into(),
        }];
        compute_logical_layout(&mut disps);
        Arc::new(DisplaySnapshot { displays: disps })
    }

    fn mk_dual_1080p_4k_snap() -> Arc<DisplaySnapshot> {
        let mut disps = vec![
            WindowsDisplay {
                info: DisplayInfo {
                    id: 1,
                    name: "Primary 1080p".into(),
                    local_x: 0,
                    local_y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 1.0,
                    primary: true,
                },
                phys_left: 0,
                phys_top: 0,
                phys_right: 1920,
                phys_bottom: 1080,
                gdi_name: r"\\.\DISPLAY1".into(),
                device_id: "TEST_1".into(),
            },
            WindowsDisplay {
                info: DisplayInfo {
                    id: 2,
                    name: "Secondary 4K".into(),
                    local_x: 1920,
                    local_y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 2.0,
                    primary: false,
                },
                phys_left: 1920,
                phys_top: 0,
                phys_right: 1920 + 3840,
                phys_bottom: 2160,
                gdi_name: r"\\.\DISPLAY2".into(),
                device_id: "TEST_2".into(),
            },
        ];
        compute_logical_layout(&mut disps);
        Arc::new(DisplaySnapshot { displays: disps })
    }

    fn mk_hook_state_with_sink(
        sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>,
    ) -> (HookState, Arc<SharedCaptureControl>) {
        let cache = Arc::new(DisplayCache::new());
        let snap = mk_single_1080p_snap();
        let control = Arc::new(SharedCaptureControl::new());
        let state = HookState {
            sink,
            control: Arc::clone(&control),
            display_cache: Arc::clone(&cache),
            // Match cache's generation so `ensure_fresh_displays` keeps our deterministic test snap.
            cached_gen: cache.generation(),
            cached_snap: snap,
            capture_hwnd: None,
            grab_active: false,
            active_grab_gen: 0,
            park_pt: POINT { x: 960, y: 540 },
            park_scale: 1.0,
            park_logical: (960.0, 540.0),
            pre_grab_pt: None,
            last_repark_from: None,
            last_repark_tick: 0,
            repark_probe: false,
            released_park: None,
            released_tick: 0,
            release_noted: false,
            release_placed: false,
            release_probe: false,
            last_hand: None,
            last_clamped_phys: None,
            held_mods: 0,
            passthrough: PassthroughTracker::default(),
            raw_input: RawInputTracker::default(),
            scroll_synth: TrackpadScrollSynthesizer::default(),
        };
        (state, control)
    }

    fn mk_hook_state() -> HookState {
        mk_hook_state_with_sink(Box::new(|_| false)).0
    }

    #[test]
    fn passthrough_bitset_tracks_keys_across_all_u64_words_and_bounds_checks() {
        let mut t = PassthroughTracker::default();
        // Cover all four 64-bit words: 0..64, 64..128, 128..192, 192..256.
        let usages = [
            hid::KEY_A,         // 0x04 (word 0)
            hid::KEY_F12,       // 0x45 (word 1)
            hid::KEY_VOLUME_UP, // 0x80 (word 2)
            hid::KEY_RIGHT_GUI, // 0xE7 (word 3)
        ];

        for &u in &usages {
            assert!(!t.is_hid_key_held(u));
            t.record_local_key(u, true);
            assert!(t.is_hid_key_held(u));
            // Auto-repeat while grabbed is suppressed without forwarding.
            assert_eq!(
                t.decide_grabbed_key(u, true),
                PassthroughDecision::SuppressWithoutForwarding
            );
            // Release while grabbed passes through locally without forwarding and clears bit.
            assert_eq!(
                t.decide_grabbed_key(u, false),
                PassthroughDecision::PassThroughLocalOnly
            );
            assert!(!t.is_hid_key_held(u));
            // Subsequent press/release while grabbed forwards to sink.
            assert_eq!(
                t.decide_grabbed_key(u, true),
                PassthroughDecision::ForwardToSink
            );
            assert_eq!(
                t.decide_grabbed_key(u, false),
                PassthroughDecision::ForwardToSink
            );
        }

        // Out-of-range HID usage (>= 256) never panics and falls back safely.
        t.record_local_key(300, true);
        assert!(!t.is_hid_key_held(300));
        assert_eq!(
            t.decide_grabbed_key(300, false),
            PassthroughDecision::ForwardToSink
        );
    }

    #[test]
    fn passthrough_key_held_before_grab_releases_locally_without_forwarding() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));

        // Press 'W' while Local -> passed through locally and tracked.
        let (suppress, _) = st.process_key_event(Some(hid::KEY_W), 0x11, 0x57, true, 0);
        assert!(!suppress);
        assert!(st.passthrough.is_hid_key_held(hid::KEY_W));

        // Cross to remote (grabbed).
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        events.lock().unwrap().clear();

        // Auto-repeat WM_KEYDOWN for locally-held 'W' must NOT be forwarded to remote and must
        // be suppressed locally.
        let (suppress_rep, _) = st.process_key_event(Some(hid::KEY_W), 0x11, 0x57, true, 0);
        assert!(suppress_rep);
        assert!(events.lock().unwrap().is_empty());

        // Releasing 'W' while grabbed must pass through locally (not suppressed), clear its bit,
        // and NOT forward an orphan up to the remote.
        let (suppress_up, _) = st.process_key_event(Some(hid::KEY_W), 0x11, 0x57, false, 0);
        assert!(!suppress_up);
        assert!(!st.passthrough.is_hid_key_held(hid::KEY_W));
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Key {
                usage: hid::KEY_W,
                down: false
            }]
        );
        events.lock().unwrap().clear();

        // Next press and release of 'W' while grabbed must forward to remote and be suppressed.
        let (sup_d, _) = st.process_key_event(Some(hid::KEY_W), 0x11, 0x57, true, 0);
        let (sup_u, _) = st.process_key_event(Some(hid::KEY_W), 0x11, 0x57, false, 0);
        assert!(sup_d);
        assert!(sup_u);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                CapturedEvent::Key {
                    usage: hid::KEY_W,
                    down: true,
                },
                CapturedEvent::Key {
                    usage: hid::KEY_W,
                    down: false,
                },
            ]
        );
    }

    #[test]
    fn passthrough_mouse_button_held_during_drag_releases_locally_without_forwarding() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));

        // Start a drag locally (Left button down).
        assert!(!st.process_mouse_button(Button::Left, true));
        assert!(st.passthrough.is_button_held(Button::Left));

        // Cross to remote while Left is still held.
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        events.lock().unwrap().clear();

        // Clicking Right button while grabbed forwards to remote without affecting Left.
        assert!(st.process_mouse_button(Button::Right, true));
        assert!(st.process_mouse_button(Button::Right, false));
        assert!(st.passthrough.is_button_held(Button::Left));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                CapturedEvent::Button {
                    button: Button::Right,
                    down: true,
                },
                CapturedEvent::Button {
                    button: Button::Right,
                    down: false,
                },
            ]
        );
        events.lock().unwrap().clear();

        // Releasing Left button while grabbed passes through locally and does NOT forward.
        assert!(!st.process_mouse_button(Button::Left, false));
        assert!(!st.passthrough.is_button_held(Button::Left));
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Button {
                button: Button::Left,
                down: false
            }]
        );
        events.lock().unwrap().clear();

        // Next Left click while grabbed forwards to remote and is suppressed locally.
        assert!(st.process_mouse_button(Button::Left, true));
        assert!(st.process_mouse_button(Button::Left, false));
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                CapturedEvent::Button {
                    button: Button::Left,
                    down: true,
                },
                CapturedEvent::Button {
                    button: Button::Left,
                    down: false,
                },
            ]
        );
    }

    #[test]
    fn passthrough_handles_all_buttons_stale_button_down_and_unmapped_or_altgr_keys() {
        let mut t = PassthroughTracker::default();
        for btn in [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::Back,
            Button::Forward,
        ] {
            t.record_local_button(btn, true);
            assert!(t.is_button_held(btn));
            assert_eq!(
                t.decide_grabbed_button(btn, false),
                PassthroughDecision::PassThroughLocalOnly
            );
            assert!(!t.is_button_held(btn));
        }

        // Fresh button press while grabbed clears a stale local bit and forwards.
        t.record_local_button(Button::Left, true);
        assert_eq!(
            t.decide_grabbed_button(Button::Left, true),
            PassthroughDecision::ForwardToSink
        );
        assert!(!t.is_button_held(Button::Left));

        // AltGr synthetic Left-Ctrl prefix held before grab releases locally.
        assert!(!t.handle_altgr_fake_lctrl(true, false));
        assert!(!t.handle_altgr_fake_lctrl(false, true));
        assert!(t.handle_altgr_fake_lctrl(false, true));

        // Unmapped VK held before grab releases locally.
        assert!(!t.handle_unmapped_vk(0xB3, true, false));
        assert!(!t.handle_unmapped_vk(0xB3, false, true));
        assert!(t.handle_unmapped_vk(0xB3, true, true));
        assert!(t.handle_unmapped_vk(0xB3, false, true));

        // Unknown XBUTTON held before grab releases locally.
        assert!(!t.handle_unknown_xbutton(true, false));
        assert!(!t.handle_unknown_xbutton(false, true));
        assert!(t.handle_unknown_xbutton(true, true));
    }

    #[test]
    fn recovery_park_prepared_before_recross_cannot_overwrite_the_new_edge() {
        let (mut hook, control) = mk_hook_state_with_sink(Box::new(|_| false));
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        let (_, park) = hook.prepare_environment_recovery(None);
        let centre = park.unwrap();
        let edge = POINT { x: 0, y: 317 };
        let mut cursor = edge;
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.store(2, Ordering::Release);
        hook.commit_park(|| cursor = centre);
        assert_eq!(cursor, edge);
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(3, Ordering::Release);
        hook.commit_park(|| cursor = centre);
        assert_eq!(cursor, edge);
    }

    #[test]
    fn ungrab_before_wm_seam_set_grab_immediately_uses_local_branch_and_warp_delta() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));

        // Simulate active grab parked at screen center (960, 540).
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_clamped_phys = None;
        assert!(st.is_parked_for_current_grab());

        // `set_grab(false)` arrives on return to Windows, BEFORE `WM_SEAM_SET_GRAB` runs, so
        // `st.grab_active` is still `true` while `desired_grab` is now `false`.
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        assert!(!st.is_parked_for_current_grab());

        // Engine's `WarpLocal` sends a `SEAM_MAGIC` move to the right entry edge (1919, 500).
        let (sup_warp, repark_warp) =
            st.process_mouse_move(POINT { x: 1919, y: 500 }, None, true);
        assert!(!sup_warp);
        assert_eq!(repark_warp, None);
        assert_eq!(st.last_clamped_phys, Some(POINT { x: 1919, y: 500 }));

        // First real post-ungrab move arrives BEFORE `WM_SEAM_SET_GRAB(0)`: must take the local
        // passthrough branch and compute delta relative to the warp point (1919, 500), NOT the
        // center park point (960, 540).
        let (sup_move, repark_move) =
            st.process_mouse_move(POINT { x: 1914, y: 502 }, None, false);
        assert!(!sup_move);
        assert_eq!(repark_move, None);
        assert_eq!(st.last_clamped_phys, Some(POINT { x: 1914, y: 502 }));
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Move {
                x: 1914.0,
                y: 502.0,
                dx: -5.0,
                dy: 2.0,
            }]
        );
    }

    #[test]
    fn park_origin_move_in_flight_at_release_cannot_pull_the_cursor_back_to_the_centre() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_clamped_phys = None;

        // The grant releases the grab and the entry warp reaches the hook first.
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        let edge = POINT { x: 1919, y: 500 };
        let t0 = 1_000;
        assert_eq!(st.process_mouse_move_ex(edge, None, true, false, t0), (false, None));

        // Windows computed this hardware sample from the park point before the warp was applied
        // and delivers it afterwards. Passing it would move the visible cursor to the centre.
        let stale = POINT { x: 963, y: 541 };
        assert_eq!(st.process_mouse_move_ex(stale, None, false, false, t0 + 1), (true, None));
        assert_eq!(st.last_clamped_phys, Some(edge));
        assert!(events.lock().unwrap().is_empty());

        // Real motion continues from the entry point.
        let next = POINT { x: 1914, y: 502 };
        assert_eq!(st.process_mouse_move_ex(next, None, false, false, t0 + 2), (false, None));
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Move { x: 1914.0, y: 502.0, dx: -5.0, dy: 2.0 }]
        );

        // After the settle window a move near the old park point is ordinary motion.
        st.last_clamped_phys = Some(edge);
        let late = t0 + REPARK_SETTLE_MS + 1;
        assert_eq!(st.process_mouse_move_ex(stale, None, false, false, late), (false, None));
    }

    /// A hand that moves 300 pixels per report towards the right edge, and the state the hook
    /// is in once the crossing report was taken and `enter_grab` parked the cursor.
    fn parked_after_a_sharp_crossing() -> (HookState, Arc<Mutex<Vec<CapturedEvent>>>, POINT) {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let taken = Arc::new(AtomicBool::new(false));
        let engine_takes = Arc::clone(&taken);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            engine_takes.load(Ordering::Acquire)
        }));
        st.last_clamped_phys = Some(POINT { x: 1019, y: 500 });
        for (i, x) in [1319, 1619].into_iter().enumerate() {
            let at = POINT { x, y: 500 };
            assert_eq!(st.process_mouse_move_ex(at, None, false, false, 984 + 8 * i as u32), (false, None));
        }
        // The report that reaches the edge: the engine takes it and asks for the grab.
        taken.store(true, Ordering::Release);
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        assert_eq!(
            st.process_mouse_move_ex(POINT { x: 1919, y: 500 }, None, false, false, 1000),
            (true, None)
        );
        // `enter_grab`: the cursor was still at (1619, 500) and is put at the centre.
        let before_park = POINT { x: 1619, y: 500 };
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_clamped_phys = None;
        st.note_repark(before_park, 1000);
        events.lock().unwrap().clear();
        (st, events, before_park)
    }

    /// The fault of 0.8.0 to 0.8.6-beta.2: the hardware sample that Windows computed before the
    /// park and delivers after it was dropped only when the hand had moved 128 pixels or less
    /// in it. A sharp move passed, measured from the park point: half a screen too far.
    #[test]
    fn a_sharp_move_measured_before_the_park_is_not_forwarded_as_a_leap_of_half_a_screen() {
        let (mut st, events, before_park) = parked_after_a_sharp_crossing();
        let park = st.park_pt;
        let stale = POINT { x: before_park.x + 300, y: before_park.y + 6 };
        assert_eq!(st.process_mouse_move_ex(stale, Some(park), false, false, 1001), (true, None));
        assert!(
            events.lock().unwrap().is_empty(),
            "forwarded as motion from the park point: {:?}",
            events.lock().unwrap()
        );
        // Every later sample is measured from the park point and is the hand's own.
        let fresh = POINT { x: park.x + 290, y: park.y + 3 };
        assert_eq!(st.process_mouse_move_ex(fresh, Some(park), false, false, 1009), (true, None));
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Move { x: 960.0, y: 540.0, dx: 290.0, dy: 3.0 }]
        );
    }

    #[test]
    fn a_sharp_move_measured_from_the_park_point_is_forwarded_whole() {
        // No leftover this time: the first sample after the park is already measured from it.
        let (mut st, events, _) = parked_after_a_sharp_crossing();
        let park = st.park_pt;
        for (i, dx) in [300, 430, 120, -200].into_iter().enumerate() {
            let at = POINT { x: park.x + dx, y: park.y - 2 };
            assert_eq!(st.process_mouse_move_ex(at, Some(park), false, false, 1008 + 8 * i as u32), (true, None));
        }
        let moved: Vec<f64> = events
            .lock()
            .unwrap()
            .iter()
            .map(|ev| match ev {
                CapturedEvent::Move { dx, .. } => *dx,
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(moved, vec![300.0, 430.0, 120.0, -200.0]);
    }

    /// The same fault on the way home: a sample computed from the park point while the grab
    /// was being released pulled the cursor to the middle of the screen when the hand was fast.
    #[test]
    fn a_sharp_move_measured_from_the_park_cannot_pull_the_cursor_to_the_centre_after_a_release() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let taken = Arc::new(AtomicBool::new(true));
        let engine_takes = Arc::clone(&taken);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            engine_takes.load(Ordering::Acquire)
        }));
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_clamped_phys = None;
        let park = st.park_pt;
        // The hand brings the cursor home from the right, 300 pixels per report.
        for tick in [984, 992] {
            let at = POINT { x: park.x - 300, y: park.y + 4 };
            assert_eq!(st.process_mouse_move_ex(at, Some(park), false, false, tick), (true, None));
        }
        events.lock().unwrap().clear();

        // The grant releases the grab and the entry warp reaches the hook first.
        taken.store(false, Ordering::Release);
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        let edge = POINT { x: 1919, y: 500 };
        assert_eq!(st.process_mouse_move_ex(edge, None, true, false, 1000), (false, None));

        let stale = POINT { x: park.x - 300, y: park.y + 4 };
        assert_eq!(st.process_mouse_move_ex(stale, None, false, false, 1001), (true, None));
        assert_eq!(st.last_clamped_phys, Some(edge));
        assert!(events.lock().unwrap().is_empty(), "{:?}", events.lock().unwrap());

        // The hand goes on from the entry point, as fast as before.
        let next = POINT { x: edge.x - 300, y: edge.y + 4 };
        assert_eq!(st.process_mouse_move_ex(next, None, false, false, 1009), (false, None));
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Move { x: 1619.0, y: 504.0, dx: -300.0, dy: 4.0 }]
        );
    }

    #[test]
    fn ungrab_without_warp_does_not_emit_huge_delta_from_park_point() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));

        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_clamped_phys = None;

        // `set_grab(false)` without `WarpLocal` (e.g. peer disconnect / `force_local`).
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);

        let (sup1, repark1) = st.process_mouse_move(POINT { x: 1915, y: 500 }, None, false);
        assert!(!sup1);
        assert_eq!(repark1, None);
        let (sup2, repark2) = st.process_mouse_move(POINT { x: 1910, y: 500 }, None, false);
        assert!(!sup2);
        assert_eq!(repark2, None);

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                CapturedEvent::Move {
                    x: 1915.0,
                    y: 500.0,
                    dx: 0.0,
                    dy: 0.0,
                },
                CapturedEvent::Move {
                    x: 1910.0,
                    y: 500.0,
                    dx: -5.0,
                    dy: 0.0,
                },
            ]
        );
    }

    #[test]
    fn grabbed_fast_flick_emits_exact_unclamped_delta_without_hotpath_repark_and_handles_drift() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            true
        }));

        st.cached_snap = mk_dual_1080p_4k_snap();
        st.recompute_park_point(POINT { x: 100, y: 100 });
        // Parks at center of the larger 4K display [1920..5760, 0..2160] -> (3840, 1080), scale 2.0.
        assert_eq!(st.park_pt, POINT { x: 3840, y: 1080 });
        assert_eq!(st.park_scale, 2.0);

        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;

        // Very fast single-packet flick (+1200, -700 physical px -> +600, -350 logical units)
        // while cursor is steadily at `park_pt`: exact delta, NO redundant `SetCursorPos` repark!
        let (sup1, repark1) = st.process_mouse_move(
            POINT { x: 5040, y: 380 },
            Some(POINT { x: 3840, y: 1080 }),
            false,
        );
        assert!(sup1);
        assert_eq!(repark1, None);

        // Suppose an external app nudged the OS cursor to (100, 100) while grabbed, and then the
        // user moves +20, -10 physical px -> hook sees (120, 90) with cur_os_pt = (100, 100).
        // Must emit exact delta (+10, -5 logical) with ZERO bogus jump AND request repark!
        let (sup2, repark2) = st.process_mouse_move(
            POINT { x: 120, y: 90 },
            Some(POINT { x: 100, y: 100 }),
            false,
        );
        assert!(sup2);
        assert_eq!(repark2, Some(POINT { x: 3840, y: 1080 }));

        let recorded = events.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        match recorded[0] {
            CapturedEvent::Move { dx, dy, .. } => {
                assert!((dx - 600.0).abs() < 1e-9);
                assert!((dy + 350.0).abs() < 1e-9);
            }
            other => panic!("expected Move, got {other:?}"),
        }
        match recorded[1] {
            CapturedEvent::Move { dx, dy, .. } => {
                assert!((dx - 10.0).abs() < 1e-9);
                assert!((dy + 5.0).abs() < 1e-9);
            }
            other => panic!("expected Move, got {other:?}"),
        }
    }

    #[test]
    fn wheel_events_emit_scroll_with_mouse_and_synthesized_trackpad_phases() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));

        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;

        // 1. Physical mouse wheel raw report + 120 notch -> ScrollEvent Mouse, precise=false, None.
        st.raw_input.record(
            ParsedRawInput::Mouse {
                is_wheel: true,
                has_real_device: true,
            },
            1000,
        );
        let (sup_m, act_m) = st.process_wheel_event(0, 120, 1002);
        assert!(sup_m);
        assert_eq!(act_m, ScrollTimerAction::None);

        // 2. Precision Touchpad raw report + fractional deltas -> Trackpad Began, Changed, Ended.
        st.raw_input.record(
            ParsedRawInput::Touchpad {
                has_real_device: true,
            },
            1100,
        );
        let (sup_tp1, act_tp1) = st.process_wheel_event(0, 18, 1102);
        assert!(sup_tp1);
        assert_eq!(act_tp1, ScrollTimerAction::Arm(TRACKPAD_SCROLL_IDLE_MS));

        let (sup_tp2, act_tp2) = st.process_wheel_event(-12, 9, 1120);
        assert!(sup_tp2);
        assert_eq!(act_tp2, ScrollTimerAction::Arm(TRACKPAD_SCROLL_IDLE_MS));

        // 80 ms idle timer fires at 1200 -> emits zero-delta Trackpad Ended.
        let act_end = st.on_trackpad_scroll_timer(1200);
        assert_eq!(act_end, ScrollTimerAction::Cancel);

        assert_eq!(
            *events.lock().unwrap(),
            vec![
                CapturedEvent::Scroll(ScrollEvent {
                    dx: 0.0,
                    dy: 120.0,
                    precise: false,
                    device: PointerDevice::Mouse,
                    phase: ScrollPhase::None,
                    momentum: MomentumPhase::None,
                }),
                CapturedEvent::Scroll(ScrollEvent {
                    dx: 0.0,
                    dy: 6.0,
                    precise: true,
                    device: PointerDevice::Trackpad,
                    phase: ScrollPhase::Began,
                    momentum: MomentumPhase::None,
                }),
                CapturedEvent::Scroll(ScrollEvent {
                    dx: -4.0,
                    dy: 3.0,
                    precise: true,
                    device: PointerDevice::Trackpad,
                    phase: ScrollPhase::Changed,
                    momentum: MomentumPhase::None,
                }),
                CapturedEvent::Scroll(ScrollEvent {
                    dx: 0.0,
                    dy: 0.0,
                    precise: true,
                    device: PointerDevice::Trackpad,
                    phase: ScrollPhase::Ended,
                    momentum: MomentumPhase::None,
                }),
            ]
        );
    }

    #[test]
    fn suspend_clears_grab_and_wake_does_not_park() {
        let (mut st, control) = mk_hook_state_with_sink(Box::new(|_| true));

        // Start grabbed on a single 1080p display, with held modifier + active trackpad scroll.
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.held_mods = MOD_LCTRL | MOD_LSHIFT;
        st.passthrough.record_local_key(hid::KEY_W, true);
        let _ = st.process_wheel_event(0, 15, 500);
        assert!(st.scroll_synth.is_active());

        assert_eq!(st.on_session_suspend(), ScrollTimerAction::Cancel);
        assert!(!st.grab_active);
        assert_eq!(st.held_mods, 0);
        assert!(!st.passthrough.is_hid_key_held(hid::KEY_W));
        assert!(!st.scroll_synth.is_active());
        assert!(!control.desired_grab.load(Ordering::Acquire));
        let (_, park) = st.prepare_environment_recovery(Some(mk_dual_1080p_4k_snap()));
        assert!(park.is_none());
    }

    #[test]
    fn rapid_ungrab_then_regrab_before_wm_disables_stale_park_deltas() {
        let (mut st, control) = mk_hook_state_with_sink(Box::new(|_| true));
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        assert!(st.is_parked_for_current_grab());

        // Ungrab then immediate re-grab before `WM_SEAM_SET_GRAB` runs.
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);

        // Must NOT compute deltas against the stale `park_pt` until `enter_grab` re-parks.
        assert!(st.is_effectively_grabbed());
        assert!(!st.is_parked_for_current_grab());
    }

    #[test]
    fn emergency_hotkey_tracks_left_and_right_modifiers() {
        let mut st = mk_hook_state();
        assert!(!st.emergency_hotkey_triggered_with_async(hid::KEY_ESCAPE, true, 0));

        st.update_modifier(hid::KEY_LEFT_CONTROL, true);
        st.update_modifier(hid::KEY_RIGHT_ALT, true);
        assert!(!st.emergency_hotkey_triggered_with_async(hid::KEY_ESCAPE, true, 0));

        st.update_modifier(hid::KEY_RIGHT_SHIFT, true);
        assert!(st.emergency_hotkey_triggered_with_async(hid::KEY_ESCAPE, true, 0));
        assert!(!st.emergency_hotkey_triggered_with_async(hid::KEY_ESCAPE, false, 0));
        assert!(!st.emergency_hotkey_triggered_with_async(hid::KEY_A, true, 0));

        // Releasing one modifier disarms the chord.
        st.update_modifier(hid::KEY_RIGHT_SHIFT, false);
        assert!(!st.emergency_hotkey_triggered_with_async(hid::KEY_ESCAPE, true, 0));

        // Async physical modifier fallback also triggers the chord when tracked mods missed a press.
        assert!(st.emergency_hotkey_triggered_with_async(
            hid::KEY_ESCAPE,
            true,
            MOD_LCTRL | MOD_LALT | MOD_LSHIFT,
        ));
    }

    #[test]
    fn emergency_hotkey_with_pre_grab_modifiers_emits_emergency_release_and_resets_flags() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let control_slot: Arc<Mutex<Option<Arc<SharedCaptureControl>>>> =
            Arc::new(Mutex::new(None));
        let sink_ctrl = Arc::clone(&control_slot);
        let next_crossing_triggers_grab = Arc::new(AtomicBool::new(false));
        let sink_regrab = Arc::clone(&next_crossing_triggers_grab);

        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            if matches!(ev, CapturedEvent::Move { .. }) && sink_regrab.load(Ordering::Acquire) {
                if let Some(ctrl) = sink_ctrl.lock().unwrap().as_ref() {
                    ctrl.desired_grab.store(true, Ordering::Release);
                    ctrl.grab_gen.fetch_add(1, Ordering::AcqRel);
                }
                return true;
            }
            false
        }));
        *control_slot.lock().unwrap() = Some(Arc::clone(&control));

        // Press Ctrl+Alt+Shift while Local (before crossing!).
        assert!(!st
            .process_key_event(Some(hid::KEY_LEFT_CONTROL), 0x1D, 0xA2, true, 0)
            .0);
        assert!(!st
            .process_key_event(Some(hid::KEY_LEFT_ALT), 0x38, 0xA4, true, 0)
            .0);
        assert!(!st
            .process_key_event(Some(hid::KEY_LEFT_SHIFT), 0x2A, 0xA0, true, 0)
            .0);

        // Cross to remote.
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        events.lock().unwrap().clear();

        // Press Escape while grabbed -> triggers emergency release even though modifiers were
        // pressed before crossing!
        let (suppress, triggered) =
            st.process_key_event(Some(hid::KEY_ESCAPE), 0x01, 0x1B, true, 0);
        assert!(suppress);
        assert!(triggered);
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::EmergencyRelease]
        );
        assert!(!control.desired_grab.load(Ordering::Acquire));
        assert!(!control.emergency_released.load(Ordering::Acquire));
        assert!(!st.grab_active);

        // Release Ctrl/Alt/Shift in Local -> all pass through and clear tracked state.
        assert!(!st
            .process_key_event(Some(hid::KEY_LEFT_SHIFT), 0x2A, 0xA0, false, 0)
            .0);
        assert!(!st
            .process_key_event(Some(hid::KEY_LEFT_ALT), 0x38, 0xA4, false, 0)
            .0);
        assert!(!st
            .process_key_event(Some(hid::KEY_LEFT_CONTROL), 0x1D, 0xA2, false, 0)
            .0);
        assert_eq!(st.held_mods, 0);
        assert!(!st.passthrough.is_hid_key_held(hid::KEY_LEFT_CONTROL));
        assert!(!st.passthrough.is_hid_key_held(hid::KEY_LEFT_ALT));
        assert!(!st.passthrough.is_hid_key_held(hid::KEY_LEFT_SHIFT));

        // Next crossing works normally (no lingering emergency bypass flag).
        st.grab_active = false;
        next_crossing_triggers_grab.store(true, Ordering::Release);
        let (sup_cross, _) = st.process_mouse_move(POINT { x: 1925, y: 500 }, None, false);
        assert!(sup_cross);
        assert!(st.is_effectively_grabbed());
    }

    #[test]
    fn decode_kbd_hid_handles_extended_specials_and_ignores_altgr_fake_ctrl() {
        let mk = |scan: u32, extended: bool| KBDLLHOOKSTRUCT {
            vkCode: 0,
            scanCode: scan,
            flags: if extended {
                LLKHF_EXTENDED
            } else {
                KBDLLHOOKSTRUCT_FLAGS(0)
            },
            time: 0,
            dwExtraInfo: 0,
        };

        assert_eq!(decode_kbd_hid(&mk(0x1E, false)), Some(hid::KEY_A));
        assert_eq!(decode_kbd_hid(&mk(0x48, true)), Some(hid::KEY_UP_ARROW));
        assert_eq!(decode_kbd_hid(&mk(0x45, true)), Some(hid::KEY_NUM_LOCK));
        assert_eq!(decode_kbd_hid(&mk(0x45, false)), Some(hid::KEY_PAUSE));
        assert_eq!(decode_kbd_hid(&mk(0x36, false)), Some(hid::KEY_RIGHT_SHIFT));
        assert_eq!(decode_kbd_hid(&mk(0x36, true)), Some(hid::KEY_RIGHT_SHIFT));
        assert_eq!(decode_kbd_hid(&mk(ALTGR_FAKE_LCTRL_SCAN, false)), None);
    }

    #[test]
    fn capture_start_and_stop_lifecycle_without_grab() {
        let (_displays, mut capture, _inject) = crate::backend();
        capture.start(Box::new(|_| false)).expect("hooks install");
        std::thread::sleep(std::time::Duration::from_millis(50));
        capture.stop();
    }

    /// Manual diagnostic test measuring whether `WH_MOUSE_LL` receives unclamped fast-flick deltas
    /// in unclipped grab mode vs. 1×1 `ClipCursor`. Ignored by default so automated runs never
    /// grab, hide, or move the owner's real cursor.
    #[test]
    #[ignore = "grabs and moves the live OS cursor via SendInput; run manually"]
    fn verify_clip_cursor_vs_ll_hook_deltas() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
        };

        let (_displays, mut capture, _inject) = crate::backend();
        let deltas = Arc::new(Mutex::new(Vec::<(f64, f64)>::new()));
        let sink_deltas = Arc::clone(&deltas);
        capture
            .start(Box::new(move |ev| {
                if let CapturedEvent::Move { dx, dy, .. } = ev {
                    sink_deltas.lock().unwrap().push((dx, dy));
                    return true;
                }
                false
            }))
            .expect("start capture");

        capture.set_grab(true);
        std::thread::sleep(std::time::Duration::from_millis(50));
        deltas.lock().unwrap().clear();

        let send_rel = |dx: i32, dy: i32| {
            let input = INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: 0,
                        dwFlags: MOUSEEVENTF_MOVE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            };
            unsafe {
                SendInput(&[input], size_of::<INPUT>() as i32);
            }
        };

        // Send a large fast-flick delta while unclipped.
        send_rel(250, -150);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let unclipped = deltas.lock().unwrap().clone();
        assert!(
            !unclipped.is_empty(),
            "expected unclamped fast-flick delta in unclipped grab mode"
        );

        capture.set_grab(false);
        capture.stop();
    }

    #[test]
    fn set_grab_true_is_noop_when_capture_not_running() {
        let cache = Arc::new(DisplayCache::new());
        let cap = WindowsCapture::new(cache);
        assert!(!cap.is_active());
        cap.set_grab(true);
        assert!(
            !cap.control.desired_grab.load(Ordering::Acquire),
            "set_grab(true) must be a no-op when capture hooks are not running"
        );
    }

    #[test]
    fn grabbed_drops_stale_pre_repark_edge_move_and_external_injected_moves() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            true
        }));

        // Simulate grab just parked from right edge (1919, 500) -> center (960, 540) at tick 1000.
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.note_repark(POINT { x: 1919, y: 500 }, 1000);

        // 1. In-flight pre-park WM_MOUSEMOVE still carrying edge coord (1920, 500) arrives 2 ms
        //    after SetCursorPos(960, 540): MUST be dropped instead of emitting (+960, -40) teleport!
        let (sup_stale, repark_stale) = st.process_mouse_move_ex(
            POINT { x: 1920, y: 500 },
            Some(POINT { x: 960, y: 540 }),
            false,
            false,
            1002,
        );
        assert!(sup_stale);
        assert_eq!(repark_stale, None);
        assert!(
            events.lock().unwrap().is_empty(),
            "stale pre-repark edge event must not emit giant teleport delta"
        );

        // 2. External software-injected (LLMHF_INJECTED) move while grabbed is suppressed locally
        //    and emitted as `SyntheticInput::Move` (forwarded only when `combine_devices == true`,
        //    never allowed to trigger `FocusTake`).
        let (sup_inj, _) = st.process_mouse_move_ex(
            POINT { x: 970, y: 540 },
            Some(POINT { x: 960, y: 540 }),
            false,
            true,
            1004,
        );
        assert!(sup_inj);
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Synthetic(SyntheticInput::Move {
                dx: 10.0,
                dy: 0.0,
            })]
        );
        events.lock().unwrap().clear();

        // 3. Real physical move from park center (+15, -5) arrives at tick 1006 -> forwards exact delta!
        let (sup_real, _) = st.process_mouse_move_ex(
            POINT { x: 975, y: 535 },
            Some(POINT { x: 960, y: 540 }),
            false,
            false,
            1006,
        );
        assert!(sup_real);
        assert_eq!(
            *events.lock().unwrap(),
            vec![CapturedEvent::Move {
                x: 960.0,
                y: 540.0,
                dx: 15.0,
                dy: -5.0,
            }]
        );
    }

    #[test]
    fn foreign_injected_buttons_wheels_and_keys_never_look_like_physical_input() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            matches!(ev, CapturedEvent::Synthetic(SyntheticInput::Key { usage: hid::KEY_H, .. }))
        }));

        // Ungrabbed key and button events still reach the session to balance a held input.
        assert!(!st.process_mouse_button_ex(Button::Left, true, true));
        assert!(!st.process_wheel_event_ex(0, 120, 100, true).0);
        assert_eq!(
            st.process_key_event_ex(Some(hid::KEY_A), 0x1E, 0x41, true, 0, true),
            (false, false)
        );
        assert_eq!(events.lock().unwrap().len(), 2);
        // Logical focus may already be remote when the hook still sees local grab state.
        // Honor the sink for both transitions of a driver-generated key.
        for down in [true, false] {
            assert_eq!(st.process_key_event_ex(Some(hid::KEY_H), 0x23, 0x48, down, 0, true), (true, false));
        }
        events.lock().unwrap().clear();

        // Grabbed: foreign injected buttons, wheels, and keys are suppressed locally and tagged as
        // `CapturedEvent::Synthetic(...)`, and injected Ctrl+Alt+Shift+Esc never triggers emergency.
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;

        assert!(st.process_mouse_button_ex(Button::Right, true, true));
        assert!(st.process_wheel_event_ex(0, 120, 200, true).0);
        assert_eq!(
            st.process_key_event_ex(
                Some(hid::KEY_ESCAPE),
                0x01,
                0x1B,
                true,
                MOD_LCTRL | MOD_LALT | MOD_LSHIFT,
                true
            ),
            (true, false)
        );

        let got = events.lock().unwrap().clone();
        assert_eq!(got.len(), 3);
        assert_eq!(
            got[0],
            CapturedEvent::Synthetic(SyntheticInput::Button {
                button: Button::Right,
                down: true,
            })
        );
        assert!(matches!(
            got[1],
            CapturedEvent::Synthetic(SyntheticInput::Scroll(_))
        ));
        assert_eq!(
            got[2],
            CapturedEvent::Synthetic(SyntheticInput::Key {
                usage: hid::KEY_ESCAPE,
                down: true,
            })
        );
        assert!(control.desired_grab.load(Ordering::Acquire));
    }

    #[test]
    fn environment_recovery_records_repark_anchor_to_filter_stale_pre_recovery_moves() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            true
        }));

        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        // Suppose old park was at (1800, 900) before a display change moves center back to (960, 540).
        st.park_pt = POINT { x: 1800, y: 900 };
        let (_, repark_pt) = st.prepare_environment_recovery(None);
        assert_eq!(repark_pt, Some(POINT { x: 960, y: 540 }));

        // A stale move still near the old park (1801, 900) right after recovery must be dropped!
        let (sup, _) = st.process_mouse_move_ex(
            POINT { x: 1801, y: 900 },
            Some(POINT { x: 960, y: 540 }),
            false,
            false,
            tick_now(),
        );
        assert!(sup);
        assert!(
            events.lock().unwrap().is_empty(),
            "stale pre-recovery move near old park_pt must be filtered after prepare_environment_recovery"
        );
    }

    #[test]
    fn decode_kbd_hid_handles_packed_e0_scancodes() {
        let packed_rctrl = KBDLLHOOKSTRUCT {
            vkCode: 0xA3,
            scanCode: 0xE01D,
            flags: KBDLLHOOKSTRUCT_FLAGS(0),
            time: 0,
            dwExtraInfo: 0,
        };
        assert_eq!(decode_kbd_hid(&packed_rctrl), Some(hid::KEY_RIGHT_CONTROL));
    }

    #[test]
    fn keyboard_watchdog_detects_missing_callbacks_even_with_recent_mouse_motion() {
        let now = 20;
        let raw = now - 5;
        assert!(!missed_hook_input(now, raw, now, WATCHDOG_STALE_MS));
        assert!(missed_hook_input(
            now,
            raw,
            u32::MAX - 200,
            WATCHDOG_KBD_MISS_MS
        ));
        assert!(!missed_hook_input(now, raw, raw - 1, WATCHDOG_KBD_MISS_MS));
        assert!(!missed_hook_input(now, raw, now + 1, WATCHDOG_KBD_MISS_MS));

        let mut tracker = RawInputTracker::default();
        tracker.record(
            ParsedRawInput::Touchpad {
                has_real_device: true,
            },
            100,
        );
        tracker.record(
            ParsedRawInput::Keyboard {
                has_real_device: true,
            },
            110,
        );
        assert_eq!(tracker.last_device(), PointerDevice::Trackpad);
    }

    #[test]
    fn review_release_probe_must_not_stay_armed_after_landing_near_park_and_drop_move_two() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_clamped_phys = None;

        // Release and place the cursor at the park point (e.g. jump key or last position at center).
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        let center = POINT { x: 960, y: 540 };
        assert_eq!(st.process_mouse_move_ex(center, None, true, false, 1000), (false, None));

        // Move 1: user moves +40 px right from center -> passes, anchor becomes (1000, 540).
        let move1 = POINT { x: 1000, y: 540 };
        assert_eq!(st.process_mouse_move_ex(move1, None, false, false, 1008), (false, None));

        // Move 2: user slows down and moves +10 px further right to (1010, 540).
        // Must NOT be dropped as a stale park-origin sample!
        let move2 = POINT { x: 1010, y: 540 };
        let (sup2, _) = st.process_mouse_move_ex(move2, None, false, false, 1016);
        assert!(!sup2, "Move 2 (+10 px further from park) was falsely dropped by lingering release_probe");
        assert_eq!(events.lock().unwrap().len(), 2);
    }

    #[test]
    fn review_foreign_injected_move_at_park_must_not_disarm_repark_probe_before_stale_sample() {
        let (mut st, events, before_park) = parked_after_a_sharp_crossing();
        let park = st.park_pt;

        // A foreign software-injected move (e.g. driver/tablet) arrives at park_pt before the
        // in-flight hardware leftover sample from before the park.
        let _ = st.process_mouse_move_ex(park, Some(park), false, true, 1001);
        events.lock().unwrap().clear();

        // Now the real hardware leftover computed from before_park arrives.
        let stale = POINT { x: before_park.x + 300, y: before_park.y };
        assert_eq!(st.process_mouse_move_ex(stale, Some(park), false, false, 1002), (true, None));
        assert!(
            events.lock().unwrap().is_empty(),
            "stale pre-park sample leaked after foreign injected event disarmed repark_probe: {:?}",
            events.lock().unwrap()
        );
    }

    #[test]
    fn review2_pending_warp_phys_drain_fails_to_arm_release_probe() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_hand = Some((300, 0, 1000));
        st.last_clamped_phys = None;

        // Grab released and synchronous re-entrant WarpLocal recorded in PENDING_WARP_PHYS
        // before WM_SEAM_SET_GRAB / note_release has run (low_level_mouse_proc lines 1461-1481).
        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        let warp_pt = POINT { x: 0, y: 540 };
        if !st.is_parked_for_current_grab() {
            st.note_placement(warp_pt);
        }

        // Fast-hand stale sample computed from park_pt (300 px > 128 px from park_pt).
        let stale = POINT { x: 960 + 300, y: 540 };
        let (sup, _) = st.process_mouse_move_ex(stale, None, false, false, 1002);
        assert!(
            sup,
            "stale fast-hand park-origin sample leaked after PENDING_WARP_PHYS drain; events={:?}",
            events.lock().unwrap()
        );
    }

    #[test]
    fn review2_post_release_genuine_move_toward_park_within_50ms_is_falsely_dropped() {
        let events = Arc::new(Mutex::new(Vec::<CapturedEvent>::new()));
        let ev_sink = Arc::clone(&events);
        let (mut st, control) = mk_hook_state_with_sink(Box::new(move |ev| {
            ev_sink.lock().unwrap().push(ev);
            false
        }));
        control.desired_grab.store(true, Ordering::Release);
        control.grab_gen.store(1, Ordering::Release);
        st.grab_active = true;
        st.active_grab_gen = 1;
        st.park_pt = POINT { x: 960, y: 540 };
        st.last_clamped_phys = None;

        control.desired_grab.store(false, Ordering::Release);
        control.grab_gen.fetch_add(1, Ordering::AcqRel);
        assert_eq!(st.process_mouse_move_ex(POINT { x: 800, y: 540 }, None, true, false, 1000), (false, None));

        // Move 1: genuine fresh move (+50 px) toward park_pt -> passes, anchor becomes (850, 540).
        assert_eq!(st.process_mouse_move_ex(POINT { x: 850, y: 540 }, None, false, false, 1008), (false, None));
        // Move 2: genuine continuation (+70 px) to (920, 540) within 50 ms of release.
        let (sup2, _) = st.process_mouse_move_ex(POINT { x: 920, y: 540 }, None, false, false, 1016);
        assert!(!sup2, "genuine Move 2 toward old park_pt was falsely dropped as stale");
    }
}
