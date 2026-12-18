//! Windows input injection via `SendInput` with `dwExtraInfo = SEAM_MAGIC`, internal cursor
//! estimate with multi-monitor union clamping (`move_rel_checked`), external local-cursor resync
//! for combined-device focus mode, virtual-desktop normalization, mouse/trackpad scroll
//! injection with fractional accumulation, and Set-1 scancode keyboard synthesis.

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use seam_proto::keymap::{hid, hid_to_win_scancode};
use seam_proto::{Button, PointerDevice, ScrollEvent, ScrollPhase};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSEEVENTF_ABSOLUTE,
    MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN,
    MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
    MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, MOUSEINPUT,
    MOUSE_EVENT_FLAGS, VIRTUAL_KEY, VK_PAUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN, XBUTTON1, XBUTTON2,
};

use super::displays::{DisplayCache, DisplaySnapshot};
use crate::remainder::whole_steps;
use crate::{Inject, MoveOutcome, SEAM_MAGIC};

/// Scale factor converting precise trackpad pixel/point deltas into Windows `WHEEL_DELTA` units
/// (`120.0` = 1 standard wheel notch ≈ 40 logical pixels).
pub(crate) const PRECISE_PIXELS_TO_WHEEL_DELTA: f64 = 3.0;

/// Clear sub-unit scroll remainders after an idle pause so stale fractions don't trigger later.
const WHEEL_ACCUM_RESET_TIMEOUT: Duration = Duration::from_millis(250);

/// Idle duration after the last Seam `SendInput` move before `WindowsInject` falls back to
/// polling `GetCursorPos()` for external (non-capture) cursor warps. While active within this
/// window, resyncs are driven strictly by `local_pointer_gen()` so asynchronous `SendInput` lag
/// or a stale pre-`move_abs` park position can never teleport or rubber-band the cursor.
const OS_CURSOR_RESYNC_IDLE: Duration = Duration::from_millis(100);

/// Pure fractional scroll accumulator shared by [`Inject::wheel`] and [`Inject::scroll`].
#[derive(Debug, Default)]
pub(crate) struct WheelAccumulator {
    accum_x: f64,
    accum_y: f64,
    last_at: Option<Instant>,
    /// See [`Inject::keep_remainders`].
    keep: bool,
}

impl WheelAccumulator {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn reset(&mut self) {
        self.accum_x = 0.0;
        self.accum_y = 0.0;
    }

    /// Convert a rich v0.2 [`ScrollEvent`] into `(hwheel_delta, vwheel_delta)` in Windows
    /// `WHEEL_DELTA` units.
    ///
    /// - `Mouse` with `precise == false`: `dx`/`dy` are already `WHEEL_DELTA` notches (120/detent).
    /// - `Trackpad` or `precise == true`: `dx`/`dy` are logical pixels/points, scaled into smooth
    ///   fractional Windows `WHEEL_DELTA` values (`< 120` values scroll smoothly in Windows apps)
    ///   and accumulated across events.
    /// - Gesture `Began` clears stale remainders from any prior gesture; `Ended`/`Cancelled` with
    ///   zero delta clears remainders without emitting a wheel message.
    pub(crate) fn step_scroll(&mut self, ev: ScrollEvent, now: Instant) -> (i32, i32) {
        let is_gesture_end = matches!(ev.phase, ScrollPhase::Ended | ScrollPhase::Cancelled);
        if is_gesture_end && ev.dx == 0.0 && ev.dy == 0.0 {
            self.reset();
            self.last_at = Some(now);
            return (0, 0);
        }

        if ev.phase == ScrollPhase::Began {
            self.reset();
        }

        let precise_units = ev.precise || ev.device == PointerDevice::Trackpad;
        let out = self.step_wheel(f64::from(ev.dx), f64::from(ev.dy), precise_units, now);

        if is_gesture_end {
            self.reset();
        }
        out
    }

    /// Accumulate a raw `(dx, dy, precise)` scroll step into integer Windows `WHEEL_DELTA` units.
    pub(crate) fn step_wheel(
        &mut self,
        dx: f64,
        dy: f64,
        precise: bool,
        now: Instant,
    ) -> (i32, i32) {
        let scale = if precise {
            PRECISE_PIXELS_TO_WHEEL_DELTA
        } else {
            1.0
        };
        let add_x = if dx.is_finite() { dx * scale } else { 0.0 };
        let add_y = if dy.is_finite() { dy * scale } else { 0.0 };

        if self
            .last_at
            .is_some_and(|t| !self.keep && now.duration_since(t) > WHEEL_ACCUM_RESET_TIMEOUT)
        {
            self.reset();
        }
        self.last_at = Some(now);

        // Reset accumulator on direction reversal so tiny residual fractions don't fight the new
        // direction.
        if add_x != 0.0 && self.accum_x != 0.0 && add_x.signum() != self.accum_x.signum() {
            self.accum_x = 0.0;
        }
        if add_y != 0.0 && self.accum_y != 0.0 && add_y.signum() != self.accum_y.signum() {
            self.accum_y = 0.0;
        }

        self.accum_x += add_x;
        self.accum_y += add_y;

        let ix = whole_steps(self.accum_x, self.keep) as i32;
        let iy = whole_steps(self.accum_y, self.keep) as i32;
        self.accum_x -= f64::from(ix);
        self.accum_y -= f64::from(iy);
        (ix, iy)
    }
}

struct InjectState {
    initialized: bool,
    display_id: u32,
    local_x: f64,
    local_y: f64,
    seen_local_gen: u64,
    last_injected_phys: Option<(i32, i32)>,
    last_move_at: Option<Instant>,
    entry_pending: bool,
    wheel: WheelAccumulator,
}

impl InjectState {
    fn new() -> Self {
        Self {
            initialized: false,
            display_id: 0,
            local_x: 0.0,
            local_y: 0.0,
            seen_local_gen: super::local_pointer_gen(),
            last_injected_phys: None,
            last_move_at: None,
            entry_pending: false,
            wheel: WheelAccumulator::new(),
        }
    }

    /// Synchronize our sub-pixel logical cursor estimate with the real OS cursor when needed:
    /// - If uninitialized or the cached display disappeared, adopt `os_pt`.
    /// - If the local physical mouse moved (`cur_local_gen != self.seen_local_gen`), immediately
    ///   adopt `os_pt` so combined-device focus mode seamlessly blends local and remote motion.
    /// - While recent Seam `SendInput` moves are in flight (`< OS_CURSOR_RESYNC_IDLE`), trust our
    ///   exact `f64` cursor estimate so asynchronous `GetCursorPos()` lag (such as the old grab
    ///   park center right after `move_abs`, or fast 1000 Hz remote motion) NEVER rewinds or
    ///   teleports the cursor.
    /// - After `OS_CURSOR_RESYNC_IDLE` of inactivity, fall back to `os_pt` if another app warped
    ///   the cursor while idle.
    fn sync_with_os_cursor_with_gen(
        &mut self,
        snap: &DisplaySnapshot,
        os_pt: Option<POINT>,
        now: Instant,
        cur_local_gen: u64,
    ) {
        let local_moved = cur_local_gen != self.seen_local_gen;
        if local_moved {
            self.seen_local_gen = cur_local_gen;
            self.entry_pending = false;
        }

        if self.initialized && !local_moved {
            if let Some(d) = snap.find_by_id(self.display_id) {
                self.local_x = self.local_x.clamp(0.0, d.max_local_x());
                self.local_y = self.local_y.clamp(0.0, d.max_local_y());

                let Some(pt) = os_pt else {
                    return;
                };

                let idle = self
                    .last_move_at
                    .is_none_or(|t| now.duration_since(t) >= OS_CURSOR_RESYNC_IDLE);
                if !idle || self.entry_pending {
                    return;
                }
                if self
                    .last_injected_phys
                    .is_some_and(|(tx, ty)| pt.x == tx && pt.y == ty)
                {
                    return;
                }
            }
        }

        let (id, lx, ly) = match os_pt {
            Some(pt) => snap.phys_to_display_local(pt),
            None => snap
                .primary()
                .map(|p| (p.info.id, 0.0, 0.0))
                .unwrap_or((0, 0.0, 0.0)),
        };
        self.display_id = id;
        self.local_x = lx;
        self.local_y = ly;
        self.last_injected_phys = os_pt.map(|pt| (pt.x, pt.y));
        self.initialized = true;
    }

    fn record_injected_phys(&mut self, px: i32, py: i32, now: Instant) {
        self.last_injected_phys = Some((px, py));
        self.last_move_at = Some(now);
    }
}

/// Normalize a physical virtual-desktop coordinate `phys` in `[origin, origin + size - 1]` into
/// the `[0, 65535]` range required by `SendInput` with `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
///
/// Maps pixel centers (`+ 0.5`) so the inverse mapping inside Windows lands on the exact target
/// physical pixel across all virtual desktop sizes and negative monitor offsets.
#[inline]
pub(crate) fn normalize_virtual_coord(phys: i32, origin: i32, size: i32) -> i32 {
    if size <= 1 {
        return 0;
    }
    let rel = (phys - origin).clamp(0, size - 1);
    if rel == 0 {
        return 0;
    }
    if rel == size - 1 {
        return 65535;
    }
    (((f64::from(rel) + 0.5) * 65536.0) / f64::from(size))
        .floor()
        .clamp(0.0, 65535.0) as i32
}

/// Send an absolute virtual-desktop mouse move to physical pixel `(phys_x, phys_y)`.
fn send_mouse_abs_phys(phys_x: i32, phys_y: i32) -> bool {
    // SAFETY: `GetSystemMetrics` takes plain metric IDs with no pointer arguments.
    let (vx, vy, vw, vh) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };

    let norm_x = normalize_virtual_coord(phys_x, vx, vw);
    let norm_y = normalize_virtual_coord(phys_y, vy, vh);

    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: norm_x,
                dy: norm_y,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: SEAM_MAGIC as usize,
            },
        },
    };
    send_inputs(&[input])
}

#[inline]
fn send_wheel_deltas(send_x: i32, send_y: i32) {
    let mut inputs = [INPUT::default(); 2];
    let mut count = 0usize;

    if send_y != 0 {
        inputs[count] = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: send_y as u32,
                    dwFlags: MOUSEEVENTF_WHEEL,
                    time: 0,
                    dwExtraInfo: SEAM_MAGIC as usize,
                },
            },
        };
        count += 1;
    }

    if send_x != 0 {
        inputs[count] = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: send_x as u32,
                    dwFlags: MOUSEEVENTF_HWHEEL,
                    time: 0,
                    dwExtraInfo: SEAM_MAGIC as usize,
                },
            },
        };
        count += 1;
    }

    send_inputs(&inputs[..count]);
}

// UIPI can reject input on the normal desktop. Remember the failing foreground
// window; allow a retry after a focus change or a transient denial. A single
// rejected event is not enough to send the cursor home.
const REJECTIONS_BEFORE_BLOCK: u32 = 3;
const REJECTION_SPAN: Duration = Duration::from_millis(300);

#[derive(Clone, Copy)]
struct Rejection {
    first: Instant,
    last: Instant,
    hwnd: isize,
    count: u32,
}

impl Rejection {
    fn note(previous: Option<Self>, now: Instant, hwnd: isize) -> Self {
        match previous {
            Some(r) if r.hwnd == hwnd => Self { last: now, count: r.count.saturating_add(1), ..r },
            _ => Self { first: now, last: now, hwnd, count: 1 },
        }
    }

    fn persistent(&self) -> bool {
        self.count >= REJECTIONS_BEFORE_BLOCK
            && self.last.duration_since(self.first) >= REJECTION_SPAN
    }
}

static REJECTION: Mutex<Option<Rejection>> = Mutex::new(None);
/// True while REJECTION is set, so accepted input never takes the lock.
static REJECTED: AtomicBool = AtomicBool::new(false);
thread_local! {
    static FAILED_UPS: std::cell::RefCell<Vec<INPUT>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn is_up(input: &INPUT) -> bool {
    unsafe {
        (input.r#type == INPUT_KEYBOARD && input.Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP))
            || (input.r#type == INPUT_MOUSE && (input.Anonymous.mi.dwFlags.0 &
                (MOUSEEVENTF_LEFTUP | MOUSEEVENTF_RIGHTUP | MOUSEEVENTF_MIDDLEUP | MOUSEEVENTF_XUP).0 != 0))
    }
}

#[inline]
fn send_inputs(inputs: &[INPUT]) -> bool {
    if inputs.is_empty() {
        return true;
    }
    // SAFETY: `inputs` is a valid contiguous slice of `INPUT` structs and `cbSize` is `size_of::<INPUT>()`.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        let hwnd = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        let mut last = REJECTION.lock().unwrap_or_else(|e| e.into_inner());
        *last = Some(Rejection::note(*last, Instant::now(), hwnd.0 as isize));
        REJECTED.store(true, Ordering::Release);
        drop(last);
        FAILED_UPS.with_borrow_mut(|ups| {
            for input in inputs.iter().skip(sent as usize).filter(|i| is_up(i)) {
                if ups.len() < 256 { ups.push(*input); }
            }
        });
        tracing::debug!(
            expected = inputs.len(),
            sent,
            "SendInput injected fewer events than requested (target window may be elevated / UIPI)"
        );
    } else if REJECTED.load(Ordering::Relaxed) {
        let mut last = REJECTION.lock().unwrap_or_else(|e| e.into_inner());
        *last = None;
        REJECTED.store(false, Ordering::Release);
    }
    sent as usize == inputs.len()
}

#[inline]
fn query_os_cursor_phys() -> Option<POINT> {
    let mut pt = POINT::default();
    // SAFETY: `GetCursorPos` writes to our stack `POINT`.
    unsafe { GetCursorPos(&mut pt) }.ok().map(|()| pt)
}

fn query_os_cursor_local(snap: &DisplaySnapshot) -> (u32, f64, f64) {
    if let Some(pt) = query_os_cursor_phys() {
        snap.phys_to_display_local(pt)
    } else if let Some(p) = snap.primary() {
        (p.info.id, 0.0, 0.0)
    } else {
        (0, 0.0, 0.0)
    }
}

/// Windows implementation of [`Inject`].
pub(crate) struct WindowsInject {
    display_cache: Arc<DisplayCache>,
    state: Mutex<InjectState>,
    pointer_overlay: super::overlay::PointerOverlay,
}

impl WindowsInject {
    fn place_absolute(&self, display_id: u32, x: f64, y: f64, allow_fallback: bool) -> bool {
        let snap = self.display_cache.snapshot();
        let Some(disp) = snap.find_by_id(display_id).or_else(|| snap.primary().filter(|_| allow_fallback)) else {
            return false;
        };

        let clamped_x = if x.is_finite() {
            x.clamp(0.0, disp.max_local_x())
        } else {
            0.0
        };
        let clamped_y = if y.is_finite() {
            y.clamp(0.0, disp.max_local_y())
        } else {
            0.0
        };

        let (px, py) = disp.local_to_phys(clamped_x, clamped_y);
        let now = Instant::now();
        let before = crate::trace_focus_enabled().then(query_os_cursor_phys).flatten();
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.initialized = true;
            // SendInput acceptance is not a delivery acknowledgement. Even after
            // an idle interval, the first relative motion starts at this entry.
            st.entry_pending = true;
            st.display_id = disp.info.id;
            st.local_x = clamped_x;
            st.local_y = clamped_y;
            st.seen_local_gen = super::local_pointer_gen();
            st.last_injected_phys = Some((px, py));
            st.last_move_at = Some(now);
        }

        let sent = send_mouse_abs_phys(px, py);
        if crate::trace_focus_enabled() {
            // `after` is read at once: it shows whether Windows applied the move synchronously.
            let after = query_os_cursor_phys();
            tracing::info!(
                target: "seam_focus",
                display_id = disp.info.id,
                target_px = px,
                target_py = py,
                before_px = before.map(|p| p.x),
                before_py = before.map(|p| p.y),
                after_px = after.map(|p| p.x),
                after_py = after.map(|p| p.y),
                sent,
                allow_fallback,
                "windows inject place_absolute"
            );
        }
        sent
    }

    pub fn new(display_cache: Arc<DisplayCache>) -> Self {
        Self {
            display_cache,
            state: Mutex::new(InjectState::new()),
            pointer_overlay: super::overlay::PointerOverlay::new(),
        }
    }
}

impl Inject for WindowsInject {
    fn set_pointer_overlay_armed(&self, armed: bool) {
        self.pointer_overlay.set_armed(armed);
    }

    fn take_pointer_overlay_events(&self) -> Vec<crate::PointerOverlayEvent> {
        self.pointer_overlay.take_events()
    }

    fn input_ready(&self) -> bool {
        let mut last = REJECTION.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(r) = *last {
            let current = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            if current.0 as isize == r.hwnd && (r.last.elapsed() < Duration::from_secs(7)
                || super::permissions::higher_privilege_window(current)) {
                return !r.persistent();
            }
            *last = None;
            REJECTED.store(false, Ordering::Release);
        }
        true
    }

    fn retry_pending_releases(&self) {
        let ups = FAILED_UPS.with_borrow_mut(std::mem::take);
        send_inputs(&ups);
    }

    fn move_rel(&self, dx: f64, dy: f64) {
        let _ = self.move_rel_checked(dx, dy);
    }

    fn move_rel_checked(&self, dx: f64, dy: f64) -> MoveOutcome {
        let snap = self.display_cache.snapshot();
        let os_pt = query_os_cursor_phys();
        let now = Instant::now();

        let (outcome, target_phys, retry_entry) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.sync_with_os_cursor_with_gen(&snap, os_pt, now, super::local_pointer_gen());

            let outcome =
                snap.step_logical_cursor_checked(st.display_id, st.local_x, st.local_y, dx, dy);
            st.display_id = outcome.display_id;
            st.local_x = outcome.x;
            st.local_y = outcome.y;

            let phys = snap
                .find_by_id(outcome.display_id)
                .map(|d| d.local_to_phys(outcome.x, outcome.y));
            if let Some((px, py)) = phys {
                st.record_injected_phys(px, py, now);
            }
            (outcome, phys, st.entry_pending)
        };

        if let Some((px, py)) = target_phys {
            if send_mouse_abs_phys(px, py) && retry_entry {
                self.state.lock().unwrap_or_else(|e| e.into_inner()).entry_pending = false;
            }
        }
        outcome
    }

    fn move_abs(&self, display_id: u32, x: f64, y: f64) {
        self.place_absolute(display_id, x, y, true);
    }

    fn place_entry(&self, display_id: u32, x: f64, y: f64) -> bool {
        self.place_absolute(display_id, x, y, false)
    }

    fn button(&self, b: Button, down: bool) {
        let (flags, mouse_data): (MOUSE_EVENT_FLAGS, u32) = match (b, down) {
            (Button::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
            (Button::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
            (Button::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
            (Button::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
            (Button::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
            (Button::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
            (Button::Back, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON1)),
            (Button::Back, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON1)),
            (Button::Forward, true) => (MOUSEEVENTF_XDOWN, u32::from(XBUTTON2)),
            (Button::Forward, false) => (MOUSEEVENTF_XUP, u32::from(XBUTTON2)),
        };

        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: 0,
                    dy: 0,
                    mouseData: mouse_data,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: SEAM_MAGIC as usize,
                },
            },
        };
        send_inputs(&[input]);
    }

    fn wheel(&self, dx: f64, dy: f64, precise: bool) {
        let (send_x, send_y) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.wheel.step_wheel(dx, dy, precise, Instant::now())
        };
        send_wheel_deltas(send_x, send_y);
    }

    fn scroll(&self, ev: ScrollEvent) {
        let (send_x, send_y) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            st.wheel.step_scroll(ev, Instant::now())
        };
        send_wheel_deltas(send_x, send_y);
    }

    fn keep_remainders(&self, on: bool) {
        let mut st = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        st.wheel.reset();
        st.wheel.keep = on;
    }

    fn lock_screen(&self) {
        // Win+L is handled by the system before any application and cannot be injected.
        // SAFETY: no arguments; the call only asks the system to lock the session.
        if let Err(error) = unsafe { windows::Win32::System::Shutdown::LockWorkStation() } {
            tracing::warn!(%error, "the system refused to lock the screen");
        }
    }

    fn key(&self, usage: u16, down: bool) {
        let Some(sc) = hid_to_win_scancode(usage) else {
            tracing::trace!(usage, down, "Ignoring unmapped HID key usage");
            return;
        };

        // Pause (`0x45` non-extended) is handled via VK_PAUSE because Windows interprets raw
        // scancode `0x45` without `KEYEVENTF_EXTENDEDKEY` inconsistently across apps.
        let (w_vk, w_scan, mut flags) = if usage == hid::KEY_PAUSE {
            (VK_PAUSE, sc.code, KEYBD_EVENT_FLAGS(0))
        } else {
            let mut f = KEYEVENTF_SCANCODE;
            if sc.extended {
                f |= KEYEVENTF_EXTENDEDKEY;
            }
            (VIRTUAL_KEY(0), sc.code, f)
        };

        if !down {
            flags |= KEYEVENTF_KEYUP;
        }

        let input = INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: w_vk,
                    wScan: w_scan,
                    dwFlags: flags,
                    time: 0,
                    dwExtraInfo: SEAM_MAGIC as usize,
                },
            },
        };
        send_inputs(&[input]);
    }

    fn cursor_pos(&self) -> (u32, f64, f64) {
        let snap = self.display_cache.snapshot();
        query_os_cursor_local(&snap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seam_proto::{DisplayInfo, MomentumPhase};

    use crate::windows::displays::{compute_logical_layout, WindowsDisplay};

    fn mk_single_1080p_snap() -> DisplaySnapshot {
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
        DisplaySnapshot { displays: disps }
    }

    #[test]
    fn only_repeated_rejections_by_one_window_block_input() {
        let t = Instant::now();
        let at = |ms| t + Duration::from_millis(ms);
        let one = Rejection::note(None, t, 7);
        assert!(!one.persistent());
        let burst = Rejection::note(Some(Rejection::note(Some(one), at(5), 7)), at(10), 7);
        assert!(!burst.persistent());
        assert!(Rejection::note(Some(burst), at(300), 7).persistent());
        assert!(!Rejection::note(Some(burst), at(300), 8).persistent());
    }

    #[test]
    fn normalize_virtual_coord_hits_every_pixel_exactly() {
        for &(origin, size) in &[(0, 1920), (0, 3840), (-1920, 3840), (-2560, 6400)] {
            for p in origin..(origin + size) {
                let norm = normalize_virtual_coord(p, origin, size);
                assert!((0..=65535).contains(&norm), "out of range: {norm}");
                let rel = p - origin;
                // Windows win32k inverse mapping: floor(norm * size / 65536).
                let decoded_shift = ((i64::from(norm) * i64::from(size)) >> 16) as i32;
                assert_eq!(
                    decoded_shift, rel,
                    "shift decode mismatch at p={p} (origin={origin}, size={size}, norm={norm})"
                );
                // Alternative rounding inverse mapping: round(norm * (size - 1) / 65535).
                let decoded_round =
                    ((f64::from(norm) * f64::from(size - 1)) / 65535.0).round() as i32;
                assert_eq!(
                    decoded_round, rel,
                    "round decode mismatch at p={p} (origin={origin}, size={size}, norm={norm})"
                );
            }
        }
    }

    #[test]
    fn wheel_accumulator_distinguishes_mouse_notches_and_smooth_trackpad() {
        let mut acc = WheelAccumulator::new();
        let t0 = Instant::now();

        // Notched mouse wheel: 120.0 -> 120 WHEEL_DELTA verbatim.
        let mouse_notch = ScrollEvent {
            dx: 0.0,
            dy: 120.0,
            precise: false,
            device: PointerDevice::Mouse,
            phase: ScrollPhase::None,
            momentum: MomentumPhase::None,
        };
        assert_eq!(acc.step_scroll(mouse_notch, t0), (0, 120));

        // Horizontal notched mouse wheel: -120.0 -> -120 HWHEEL verbatim.
        let mouse_h = ScrollEvent {
            dx: -120.0,
            dy: 0.0,
            precise: false,
            device: PointerDevice::Mouse,
            phase: ScrollPhase::None,
            momentum: MomentumPhase::None,
        };
        assert_eq!(
            acc.step_scroll(mouse_h, t0 + Duration::from_millis(10)),
            (-120, 0)
        );

        // Trackpad precise scroll: sub-notch fractional pixels accumulate smoothly (< 120).
        let tp_began = ScrollEvent {
            dx: 0.0,
            dy: 0.2, // 0.2 * 3.0 = 0.6 (< 1.0, stays in accumulator)
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::Began,
            momentum: MomentumPhase::None,
        };
        assert_eq!(
            acc.step_scroll(tp_began, t0 + Duration::from_millis(20)),
            (0, 0)
        );

        let tp_changed = ScrollEvent {
            dx: 0.0,
            dy: 0.2, // 0.6 + 0.6 = 1.2 -> emits 1, keeps 0.2
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::Changed,
            momentum: MomentumPhase::None,
        };
        assert_eq!(
            acc.step_scroll(tp_changed, t0 + Duration::from_millis(30)),
            (0, 1)
        );

        let tp_smooth = ScrollEvent {
            dx: 4.0,  // 4.0 * 3.0 = 12
            dy: -5.0, // direction reversal clears +0.2 remainder -> -15
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::Changed,
            momentum: MomentumPhase::None,
        };
        assert_eq!(
            acc.step_scroll(tp_smooth, t0 + Duration::from_millis(40)),
            (12, -15)
        );

        // Zero-delta Ended clears remainder and emits nothing.
        let tp_frac = ScrollEvent {
            dx: 0.0,
            dy: 0.25, // 0.75 remainder
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::Changed,
            momentum: MomentumPhase::None,
        };
        assert_eq!(
            acc.step_scroll(tp_frac, t0 + Duration::from_millis(50)),
            (0, 0)
        );
        let tp_end = ScrollEvent {
            dx: 0.0,
            dy: 0.0,
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::Ended,
            momentum: MomentumPhase::None,
        };
        assert_eq!(
            acc.step_scroll(tp_end, t0 + Duration::from_millis(60)),
            (0, 0)
        );
        // Remainder was cleared, so another 0.25 (0.75) does not cross 1.0.
        assert_eq!(
            acc.step_scroll(tp_began, t0 + Duration::from_millis(70)),
            (0, 0)
        );
    }

    #[test]
    fn kept_remainders_of_slowed_scrolling_add_up_across_pauses() {
        for percent in (5..=60).map(|k| k * 5) {
            let mut acc = WheelAccumulator::new();
            acc.keep = true;
            let t0 = Instant::now();
            // A high-resolution wheel: 15 units at a time, half a second apart.
            let ev = ScrollEvent {
                dx: -15.0 * percent as f32 / 100.0,
                dy: 15.0 * percent as f32 / 100.0,
                device: PointerDevice::Mouse,
                ..ScrollEvent::default()
            };
            let sum = (0..200)
                .map(|i| acc.step_scroll(ev, t0 + Duration::from_millis(500 * i)))
                .fold((0, 0), |a, d| (a.0 + d.0, a.1 + d.1));
            assert_eq!(sum, (-30 * percent, 30 * percent), "{percent} %");
        }
    }

    #[test]
    fn wheel_accumulator_resets_after_idle_and_ignores_non_finite() {
        let mut acc = WheelAccumulator::new();
        let t0 = Instant::now();

        // Accumulate 0.9 WHEEL_DELTA (0.3 px * 3.0).
        assert_eq!(acc.step_wheel(0.0, 0.3, true, t0), (0, 0));
        // After 300 ms idle (> 250 ms), remainder resets so another 0.3 px does not cross 1.
        assert_eq!(
            acc.step_wheel(0.0, 0.3, true, t0 + Duration::from_millis(300)),
            (0, 0)
        );
        // NaN / Infinity safely ignored.
        assert_eq!(
            acc.step_wheel(
                f64::NAN,
                f64::INFINITY,
                true,
                t0 + Duration::from_millis(310)
            ),
            (0, 0)
        );
    }

    #[test]
    fn unconfirmed_entry_keeps_its_anchor_until_retry_or_real_local_motion() {
        let snap = mk_single_1080p_snap();
        let mut st = InjectState::new();
        let now = Instant::now();
        let generation = st.seen_local_gen;
        st.initialized = true;
        st.display_id = 1;
        st.local_x = 0.0;
        st.local_y = 317.0;
        st.entry_pending = true;
        let parked = Some(POINT { x: 960, y: 540 });
        st.sync_with_os_cursor_with_gen(&snap, parked, now, generation);
        assert_eq!((st.local_x, st.local_y), (0.0, 317.0));
        st.sync_with_os_cursor_with_gen(&snap, parked, now, generation + 1);
        assert_eq!((st.local_x, st.local_y), (960.0, 540.0));
    }

    #[test]
    fn inject_state_resyncs_on_local_cursor_move_and_never_teleports_on_lagging_getcursorpos() {
        let snap = mk_single_1080p_snap();
        let mut st = InjectState::new();
        let t0 = Instant::now();
        let mut gen = st.seen_local_gen;

        // Initial sync adopts OS cursor (500, 400).
        st.sync_with_os_cursor_with_gen(&snap, Some(POINT { x: 500, y: 400 }), t0, gen);
        assert_eq!(st.display_id, 1);
        assert_eq!((st.local_x, st.local_y), (500.0, 400.0));

        // Simulate `move_abs(1, 1919, 400)` on re-entry from Mac, followed 1 ms later by remote
        // motion while async `GetCursorPos()` STILL reports the old grab park center (960, 540)!
        // Must NOT teleport back to (960, 540)!
        st.display_id = 1;
        st.local_x = 1919.0;
        st.local_y = 400.0;
        st.record_injected_phys(1919, 400, t0);
        st.sync_with_os_cursor_with_gen(
            &snap,
            Some(POINT { x: 960, y: 540 }),
            t0 + Duration::from_millis(1),
            gen,
        );
        assert!((st.local_x - 1919.0).abs() < 1e-9);
        assert!((st.local_y - 400.0).abs() < 1e-9);

        // Simulate sub-pixel remote step to (1914.4, 400.3) during rapid motion: lagging OS cursor
        // (1919, 400) does NOT rewind sub-pixel estimate!
        st.local_x = 1914.4;
        st.local_y = 400.3;
        st.record_injected_phys(1914, 400, t0 + Duration::from_millis(2));
        st.sync_with_os_cursor_with_gen(
            &snap,
            Some(POINT { x: 1919, y: 400 }),
            t0 + Duration::from_millis(3),
            gen,
        );
        assert!((st.local_x - 1914.4).abs() < 1e-9);
        assert!((st.local_y - 400.3).abs() < 1e-9);

        // Real local mouse move bumps `local_pointer_gen` -> immediately resyncs to (1200, 700)!
        gen += 1;
        st.sync_with_os_cursor_with_gen(
            &snap,
            Some(POINT { x: 1200, y: 700 }),
            t0 + Duration::from_millis(4),
            gen,
        );
        assert_eq!((st.local_x, st.local_y), (1200.0, 700.0));

        // After >= 100 ms idle, an external app warp to (1201, 700) also resyncs cleanly.
        st.record_injected_phys(1200, 700, t0 + Duration::from_millis(5));
        st.sync_with_os_cursor_with_gen(
            &snap,
            Some(POINT { x: 1201, y: 700 }),
            t0 + Duration::from_millis(120),
            gen,
        );
        assert_eq!((st.local_x, st.local_y), (1201.0, 700.0));
    }

    /// Live injection smoke test (ignored by default so automated test runs do not move the user's
    /// real mouse cursor). Run manually with:
    /// `cargo test -p seam-platform -- --ignored inject_live_move_roundtrip`
    #[test]
    #[ignore = "moves the live OS cursor via SendInput; run manually"]
    fn inject_live_move_roundtrip() {
        let (displays, _capture, inject) = crate::backend();
        let list = displays.list();
        assert!(!list.is_empty(), "expected at least one active display");

        let (orig_id, orig_x, orig_y) = inject.cursor_pos();
        let primary = list.iter().find(|d| d.primary).unwrap_or(&list[0]);

        let target_x = (f64::from(primary.width) * 0.5).floor();
        let target_y = (f64::from(primary.height) * 0.5).floor();

        inject.move_abs(primary.id, target_x, target_y);
        std::thread::sleep(Duration::from_millis(25));
        let (got_id, got_x, got_y) = inject.cursor_pos();
        assert_eq!(got_id, primary.id);
        assert!(
            (got_x - target_x).abs() <= 2.0 && (got_y - target_y).abs() <= 2.0,
            "expected ({target_x}, {target_y}), got ({got_x}, {got_y})"
        );

        let outcome = inject.move_rel_checked(25.0, -15.0);
        assert_eq!(outcome.display_id, primary.id);
        assert_eq!(outcome.blocked, None);
        std::thread::sleep(Duration::from_millis(25));
        let (got_id2, got_x2, got_y2) = inject.cursor_pos();
        assert_eq!(got_id2, primary.id);
        assert!(
            (got_x2 - (target_x + 25.0)).abs() <= 2.0 && (got_y2 - (target_y - 15.0)).abs() <= 2.0,
            "expected ({}, {}), got ({got_x2}, {got_y2})",
            target_x + 25.0,
            target_y - 15.0
        );

        // Restore cursor where the user originally had it.
        inject.move_abs(orig_id, orig_x, orig_y);
    }
}
