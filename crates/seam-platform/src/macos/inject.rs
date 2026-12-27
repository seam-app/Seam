//! macOS synthetic input injection via Quartz Event Services (`CGEvent`).
//!
//! # Key Details
//! - Uses a dedicated `CGEventSource(kCGEventSourceStateHIDSystemState)` with
//!   `localEventsSuppressionInterval = 0.0` so local input is never suppressed after injection.
//! - Promotes the calling inject thread (and the lazy trackpad idle-end timer thread) to
//!   `QOS_CLASS_USER_INTERACTIVE` so Apple Silicon schedules injection on Performance cores.
//! - Stamps `kCGEventSourceUserData = SEAM_MAGIC` on both the `CGEventSource` and every posted
//!   `CGEvent` so [`super::capture::MacCapture`] ignores Seam's own synthetic events.
//! - Maintains an internal display-local logical cursor estimate `(display_id, local_x, local_y)`
//!   advanced via step-and-clamp multi-monitor geometry (`move_rel_checked` reports outer-edge
//!   blocking while shared same-host monitor edges never block), automatically re-syncing from
//!   the live OS cursor whenever the local Mac trackpad/mouse moves (`combine_devices` support).
//! - Explicitly sets `kCGMouseEventSubtype = kCGEventMouseSubtypeDefault (0)` on all mouse move,
//!   drag, and button events so macOS and third-party mouse tools never see tablet/touch subtypes.
//! - Distinguishes mouse wheel vs trackpad scroll injection (`Inject::scroll`):
//!   - `Mouse`: `CGScrollEventUnit::Line`, `IsContinuous = 0`, NO phase fields, integer lines with
//!     fraction accumulation — classified as a physical mouse wheel by LinearMouse / Mos / Scroll
//!     Reverser.
//!   - `Trackpad`: `CGScrollEventUnit::Pixel`, `IsContinuous = 1`, explicit `ScrollPhase` and
//!     `MomentumPhase` (synthesizing `Began` and 80 ms idle `Ended` when the source omits phases).
//! - Tracks held modifier state internally while re-reading live HID CapsLock state
//!   (`CGEventSourceFlagsState(kCGEventSourceStateHIDSystemState)`) before composing key event
//!   flags so local CapsLock toggles on the Mac never invert typed case.
//! - Marks key auto-repeats (`Inject::key_repeat`) with `kCGKeyboardEventAutorepeat = 1` so
//!   macOS press-and-hold accent popovers and games receive proper repeat semantics.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use objc2::rc::autoreleasepool;
use objc2_app_kit::NSEvent;
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFilterMask, CGEventFlags, CGEventMouseSubtype, CGEventSource,
    CGEventSourceStateID, CGEventSuppressionState, CGEventTapLocation, CGEventType,
    CGMainDisplayID, CGMomentumScrollPhase, CGMouseButton, CGScrollEventUnit, CGScrollPhase,
};
use seam_proto::keymap::{self, hid};
use seam_proto::{Button, MomentumPhase, PointerDevice, ScrollEvent, ScrollPhase};

use super::displays::active_display_rects;
use super::ffi;
use super::logic::{
    display_local_to_global, encode_cg_momentum_phase, encode_cg_scroll_phase,
    global_to_display_local, is_modifier_or_capslock, step_logical_cursor_checked, DisplayRect,
    MacScrollInjector, MacScrollOp, ModifierState, CG_MOMENTUM_PHASE_BEGIN,
    CG_MOMENTUM_PHASE_CONTINUE, CG_MOMENTUM_PHASE_END, CG_MOMENTUM_PHASE_NONE,
    CG_MOUSE_SUBTYPE_DEFAULT, CG_SCROLL_PHASE_BEGAN, CG_SCROLL_PHASE_CANCELLED,
    CG_SCROLL_PHASE_CHANGED, CG_SCROLL_PHASE_ENDED, CG_SCROLL_PHASE_MAY_BEGIN,
};
use crate::remainder::MoveDeltas;
use crate::{Inject, MoveOutcome, SEAM_MAGIC};

// Compile-time checks verifying pure-logic constants match Apple's CoreGraphics SDK enums.
const _: () = {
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

/// Maximum pointer distance (in Quartz points) between consecutive clicks to increment clickState.
const DOUBLE_CLICK_MAX_DIST_PT: f64 = 4.0;
/// Fallback double-click interval if `NSEvent::doubleClickInterval()` returns an invalid value.
const FALLBACK_DOUBLE_CLICK_SECS: f64 = 0.5;
/// Maximum age of cached active display rectangles before refreshing.
const DISPLAY_CACHE_TTL: Duration = Duration::from_millis(500);
/// How long after an entry placement the focus trace reports cursor readings.
const PLACEMENT_TRACE: Duration = Duration::from_secs(1);

/// Wrapper around `CFRetained<CGEventSource>` serialized by `MacInject`'s internal `Mutex`.
struct SendEventSource(CFRetained<CGEventSource>);

// SAFETY: `SendEventSource` is exclusively stored inside `Mutex<InjectState>`, so all access to
// the underlying `CGEventSourceRef` is strictly serialized.
unsafe impl Send for SendEventSource {}

#[derive(Clone, Copy)]
struct LastClick {
    button: Button,
    time: Instant,
    x: f64,
    y: f64,
    count: i64,
}

#[derive(Default)]
struct HeldButtons {
    bits: u8,
    /// Active clickState carried by each button from its last press to its matching release.
    click_counts: [i64; 5],
}

impl HeldButtons {
    const fn index(b: Button) -> usize {
        match b {
            Button::Left => 0,
            Button::Right => 1,
            Button::Middle => 2,
            Button::Back => 3,
            Button::Forward => 4,
        }
    }

    fn set(&mut self, b: Button, down: bool, click_count: i64) {
        let idx = Self::index(b);
        if down {
            self.bits |= 1u8 << idx;
            self.click_counts[idx] = click_count;
        } else {
            self.bits &= !(1u8 << idx);
        }
    }

    fn release_click_count(&self, b: Button) -> i64 {
        self.click_counts[Self::index(b)].max(1)
    }

    /// As [`Self::move_event_spec`], for a move made in place of a report of this computer's
    /// own device while the hand holds `drag`. A button held from another computer comes first.
    fn carried_move_event_spec(&self, drag: Option<Button>) -> (CGEventType, CGMouseButton, Option<i64>) {
        match drag {
            Some(button) if self.bits == 0 => {
                Self { bits: 1u8 << Self::index(button), click_counts: [0; 5] }.move_event_spec()
            }
            _ => self.move_event_spec(),
        }
    }

    /// Choose the appropriate move/drag event type and button number for the currently held buttons.
    fn move_event_spec(&self) -> (CGEventType, CGMouseButton, Option<i64>) {
        if (self.bits & (1 << 0)) != 0 {
            (CGEventType::LeftMouseDragged, CGMouseButton::Left, None)
        } else if (self.bits & (1 << 1)) != 0 {
            (CGEventType::RightMouseDragged, CGMouseButton::Right, None)
        } else if (self.bits & (1 << 2)) != 0 {
            (
                CGEventType::OtherMouseDragged,
                CGMouseButton::Center,
                Some(2),
            )
        } else if (self.bits & (1 << 3)) != 0 {
            (CGEventType::OtherMouseDragged, CGMouseButton(3), Some(3))
        } else if (self.bits & (1 << 4)) != 0 {
            (CGEventType::OtherMouseDragged, CGMouseButton(4), Some(4))
        } else {
            (CGEventType::MouseMoved, CGMouseButton::Left, None)
        }
    }
}

struct InjectState {
    source: Option<SendEventSource>,
    /// Current logical cursor estimate as `(display_id, local_x, local_y)`.
    cursor: Option<(u32, f64, f64)>,
    /// When the cursor was last placed at an entry point.
    placed_at: Option<Instant>,
    /// Where the system had the cursor before that placement, and where it was placed
    /// (global points). Entry placements only.
    placed_from_to: Option<((f64, f64), (f64, f64))>,
    /// Last observed `ffi::local_pointer_gen()` so local Mac trackpad/mouse movement invalidates
    /// our cached cursor estimate without polling WindowServer during 1000 Hz remote injection.
    seen_local_gen: u64,
    displays: Vec<DisplayRect>,
    displays_refreshed: Option<Instant>,
    held_buttons: HeldButtons,
    last_click: Option<LastClick>,
    modifiers: ModifierState,
    move_deltas: MoveDeltas,
    scroll: MacScrollInjector,
    scroll_end_deadline: Option<Instant>,
    timer_stopped: bool,
}

impl InjectState {
    fn new() -> Self {
        let source = create_event_source().map(SendEventSource);
        let initial_caps = current_hid_caps_lock();
        Self {
            source,
            cursor: None,
            placed_at: None,
            placed_from_to: None,
            seen_local_gen: ffi::local_pointer_gen(),
            displays: Vec::new(),
            displays_refreshed: None,
            held_buttons: HeldButtons::default(),
            last_click: None,
            modifiers: ModifierState::new(initial_caps),
            move_deltas: MoveDeltas::default(),
            scroll: MacScrollInjector::new(),
            scroll_end_deadline: None,
            timer_stopped: false,
        }
    }

    fn source_ref(&self) -> Option<&CGEventSource> {
        self.source.as_ref().map(|s| &*s.0)
    }

    fn ensure_displays(&mut self, force: bool) {
        let now = Instant::now();
        let expired = self
            .displays_refreshed
            .is_none_or(|t| now.duration_since(t) >= DISPLAY_CACHE_TTL);
        if force || expired || self.displays.is_empty() {
            self.displays = active_display_rects();
            self.displays_refreshed = Some(now);
        }
    }

    fn ensure_cursor(&mut self) -> (u32, f64, f64) {
        let cur_local_gen = ffi::local_pointer_gen();
        let local_moved = cur_local_gen != self.seen_local_gen;
        let tracked = self.cursor;
        if local_moved {
            self.seen_local_gen = cur_local_gen;
            self.cursor = None;
        }

        if let Some((id, lx, ly)) = self.cursor {
            if let Some(d) = self
                .displays
                .iter()
                .find(|d| d.id == id && d.width_i64() > 0 && d.height_i64() > 0)
            {
                let clx = lx.clamp(0.0, d.max_local_x());
                let cly = ly.clamp(0.0, d.max_local_y());
                self.cursor = Some((id, clx, cly));
                return (id, clx, cly);
            }
            if self.displays.is_empty() {
                return (id, lx, ly);
            }
        }
        let (gx, gy) = query_os_cursor_global().unwrap_or((0.0, 0.0));
        // A local move right after an entry placement: the system can still report the park
        // point, because the placement is a posted event. The placed position stays.
        let stale = match (tracked, self.placed_at, self.placed_from_to) {
            (Some(_), Some(at), Some((before, placed))) if local_moved => {
                super::logic::reading_predates_placement((gx, gy), before, placed, at.elapsed().as_millis() as u64)
            }
            _ => false,
        };
        let local = match tracked {
            Some(tracked) if stale => tracked,
            _ => global_to_display_local(gx, gy, &self.displays, CGMainDisplayID()),
        };
        if local_moved && crate::trace_focus_enabled() {
            // Right after an entry placement this shows whether the system already has the
            // cursor where it was placed, or still where it was parked.
            if let Some(since) = self.placed_at.map(|at| at.elapsed()).filter(|d| *d < PLACEMENT_TRACE) {
                tracing::info!(
                    target: "seam_focus",
                    tracked_display = tracked.map(|c| c.0),
                    tracked_x = tracked.map(|c| c.1),
                    tracked_y = tracked.map(|c| c.2),
                    system_gx = gx,
                    system_gy = gy,
                    display_id = local.0,
                    x = local.1,
                    y = local.2,
                    us_after_placement = since.as_micros() as u64,
                    kept_placed = stale,
                    "macos inject cursor read from the system after a local move"
                );
            }
        }
        self.cursor = Some(local);
        local
    }

    /// Build and post a single [`MacScrollOp`] via `CGEventCreateScrollWheelEvent2`.
    fn post_scroll_op(&self, op: MacScrollOp) {
        let flags = CGEventFlags::from_bits_retain(self.modifiers.cg_flags_bits(false));
        match op {
            MacScrollOp::MouseLines { wheel1, wheel2 } => {
                // Physical mouse wheel semantics: line units, IsContinuous = 0, NO phase fields.
                // LinearMouse, Mos, and Scroll Reverser classify this identically to a real mouse.
                let wheel_count = if wheel2 != 0 { 2 } else { 1 };
                let Some(ev) = CGEvent::new_scroll_wheel_event2(
                    self.source_ref(),
                    CGScrollEventUnit::Line,
                    wheel_count,
                    wheel1,
                    wheel2,
                    0,
                ) else {
                    return;
                };
                CGEvent::set_integer_value_field(
                    Some(&ev),
                    CGEventField::ScrollWheelEventIsContinuous,
                    0,
                );
                CGEvent::set_flags(Some(&ev), flags);
                stamp_and_post(&ev);
            }
            MacScrollOp::TrackpadPixels {
                wheel1,
                wheel2,
                scroll_phase,
                momentum_phase,
            } => {
                // Continuous trackpad semantics: pixel units, IsContinuous = 1, explicit
                // ScrollPhase and MomentumPhase fields.
                let Some(ev) = CGEvent::new_scroll_wheel_event2(
                    self.source_ref(),
                    CGScrollEventUnit::Pixel,
                    2,
                    wheel1,
                    wheel2,
                    0,
                ) else {
                    return;
                };
                CGEvent::set_integer_value_field(
                    Some(&ev),
                    CGEventField::ScrollWheelEventIsContinuous,
                    1,
                );
                CGEvent::set_integer_value_field(
                    Some(&ev),
                    CGEventField::ScrollWheelEventScrollPhase,
                    encode_cg_scroll_phase(scroll_phase),
                );
                CGEvent::set_integer_value_field(
                    Some(&ev),
                    CGEventField::ScrollWheelEventMomentumPhase,
                    encode_cg_momentum_phase(momentum_phase),
                );
                CGEvent::set_flags(Some(&ev), flags);
                stamp_and_post(&ev);
            }
        }
    }
}

struct InjectShared {
    state: Mutex<InjectState>,
    scroll_cvar: Condvar,
}

/// macOS [`Inject`] backend.
pub struct MacInject {
    shared: Arc<InjectShared>,
    scroll_timer_thread: Mutex<Option<JoinHandle<()>>>,
}

impl MacInject {
    fn place_absolute(&self, display_id: u32, x: f64, y: f64, allow_fallback: bool) -> bool {
        ffi::ensure_current_thread_user_interactive_qos();

        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ensure_displays(true);
        st.seen_local_gen = ffi::local_pointer_gen();

        let target = st
            .displays
            .iter()
            .copied()
            .find(|d| d.id == display_id)
            .or_else(|| st.displays.iter().copied().find(|d| d.primary))
            .or_else(|| st.displays.first().copied());

        if !allow_fallback && target.is_none_or(|d| d.id != display_id) { return false; }
        let (gx, gy) = if let Some(d) = target {
            let lx = if x.is_finite() {
                x.clamp(0.0, d.max_local_x())
            } else {
                0.0
            };
            let ly = if y.is_finite() {
                y.clamp(0.0, d.max_local_y())
            } else {
                0.0
            };
            st.cursor = Some((d.id, lx, ly));
            (d.x + lx, d.y + ly)
        } else {
            let fx = if x.is_finite() { x } else { 0.0 };
            let fy = if y.is_finite() { y } else { 0.0 };
            st.cursor = Some((display_id, fx, fy));
            (fx, fy)
        };

        let (ev_type, cg_btn, other_btn_num) = st.held_buttons.move_event_spec();
        let flags = CGEventFlags::from_bits_retain(st.modifiers.cg_flags_bits(false));
        let Some(ev) = CGEvent::new_mouse_event(
            st.source_ref(),
            ev_type,
            CGPoint::new(gx, gy),
            cg_btn,
        ) else {
            return false;
        };

        if let Some(num) = other_btn_num {
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventButtonNumber, num);
        }
        set_default_mouse_subtype(&ev);
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaX, 0);
        CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaY, 0);
        CGEvent::set_flags(Some(&ev), flags);
        let before = (!allow_fallback || crate::trace_focus_enabled()).then(query_os_cursor_global).flatten();
        if !allow_fallback && ev_type == CGEventType::MouseMoved {
            crate::warp::native::mode().post((gx, gy), || {
                let measured = before.filter(|&p| {
                    x.is_finite() && y.is_finite()
                        && super::logic::on_display(p, &st.displays)
                        && super::logic::on_display((gx, gy), &st.displays)
                });
                (measured, ffi::capture_clock_ms())
            });
        } else {
            crate::warp::native::cancel();
        }
        crate::warp::crossing::PLACEMENT.posting(!allow_fallback);
        stamp_and_post(&ev);
        st.placed_at = Some(Instant::now());
        st.placed_from_to = before.filter(|_| !allow_fallback).map(|before| (before, (gx, gy)));
        if crate::trace_focus_enabled() {
            // `after` is read at once: it shows whether the system applied the move already.
            let after = query_os_cursor_global();
            tracing::info!(
                target: "seam_focus",
                display_id,
                x,
                y,
                gx,
                gy,
                before_gx = before.map(|p| p.0),
                before_gy = before.map(|p| p.1),
                after_gx = after.map(|p| p.0),
                after_gy = after.map(|p| p.1),
                allow_fallback,
                "macos inject place_absolute"
            );
        }
        true
    }

    pub fn new() -> Self {
        Self {
            shared: Arc::new(InjectShared {
                state: Mutex::new(InjectState::new()),
                scroll_cvar: Condvar::new(),
            }),
            scroll_timer_thread: Mutex::new(None),
        }
    }

    /// Lazily spawn the dedicated `Condvar`-driven timer thread that emits synthetic
    /// `ScrollPhase::Ended` after 80 ms of idle when a source omits trackpad phases.
    fn ensure_scroll_timer_thread(&self) {
        let mut guard = self
            .scroll_timer_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.is_some() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name("seam-mac-scroll-end".into())
            .spawn(move || {
                ffi::set_current_thread_user_interactive_qos();
                let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if st.timer_stopped {
                        break;
                    }
                    let Some(deadline) = st.scroll_end_deadline else {
                        st = shared.scroll_cvar.wait(st).unwrap_or_else(|e| e.into_inner());
                        continue;
                    };
                    let now = Instant::now();
                    if now >= deadline {
                        let op = st.scroll.poll_idle(now);
                        st.scroll_end_deadline = st.scroll.idle_deadline();
                        if let Some(op) = op {
                            st.post_scroll_op(op);
                        }
                    } else {
                        let (g, _) = shared
                            .scroll_cvar
                            .wait_timeout(st, deadline.saturating_duration_since(now))
                            .unwrap_or_else(|e| e.into_inner());
                        st = g;
                    }
                }
            })
            .ok();
        *guard = handle;
    }

    fn inject_key(&self, usage: u16, down: bool, autorepeat: bool) {
        ffi::ensure_current_thread_user_interactive_qos();

        // Modifiers and CapsLock never emit KeyDown(autorepeat=1) on macOS; suppressing repeats
        // prevents held modifiers/CapsLock from Windows from rapidly toggling CapsLock or spamming
        // FlagsChanged events.
        if autorepeat && is_modifier_or_capslock(usage) {
            return;
        }

        let Some(vk) = keymap::hid_to_mac_keycode(usage) else {
            tracing::trace!(
                usage,
                down,
                autorepeat,
                "Ignoring unmapped HID usage on macOS inject"
            );
            return;
        };

        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());

        // Re-read the live HID CapsLock flag before composing flags so a local CapsLock toggle on
        // the Mac never inverts typed case. On a CapsLock release (`down == false`), preserve the
        // toggled value we just posted on `down == true` to avoid racing WindowServer latching.
        if !(usage == hid::KEY_CAPS_LOCK && !down) {
            st.modifiers.set_caps_lock(current_hid_caps_lock());
        }

        let is_mod_or_caps = if autorepeat {
            false
        } else {
            st.modifiers.update(usage, down)
        };
        let flags =
            CGEventFlags::from_bits_retain(st.modifiers.cg_flags_bits(is_keypad_usage(usage)));

        let Some(ev) = CGEvent::new_keyboard_event(st.source_ref(), vk, down) else {
            return;
        };

        if is_mod_or_caps {
            CGEvent::set_type(Some(&ev), CGEventType::FlagsChanged);
        } else if down {
            CGEvent::set_integer_value_field(
                Some(&ev),
                CGEventField::KeyboardEventAutorepeat,
                i64::from(autorepeat),
            );
        }
        CGEvent::set_flags(Some(&ev), flags);
        stamp_and_post(&ev);
    }
}

impl Drop for MacInject {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.timer_stopped = true;
        }
        self.shared.scroll_cvar.notify_all();
        let handle = self
            .scroll_timer_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

#[inline]
fn current_hid_caps_lock() -> bool {
    CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState)
        .contains(CGEventFlags::MaskAlphaShift)
}

fn create_event_source() -> Option<CFRetained<CGEventSource>> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)?;
    CGEventSource::set_user_data(Some(&source), i64::from(SEAM_MAGIC));
    CGEventSource::set_local_events_suppression_interval(Some(&source), 0.0);

    let permit_all = CGEventFilterMask::PermitLocalMouseEvents
        | CGEventFilterMask::PermitLocalKeyboardEvents
        | CGEventFilterMask::PermitSystemDefinedEvents;
    CGEventSource::set_local_events_filter_during_suppression_state(
        Some(&source),
        permit_all,
        CGEventSuppressionState::EventSuppressionStateSuppressionInterval,
    );
    CGEventSource::set_local_events_filter_during_suppression_state(
        Some(&source),
        permit_all,
        CGEventSuppressionState::EventSuppressionStateRemoteMouseDrag,
    );
    Some(source)
}

pub(super) fn query_os_cursor_global() -> Option<(f64, f64)> {
    let ev = CGEvent::new(None)?;
    let pt = CGEvent::location(Some(&ev));
    Some((pt.x, pt.y))
}

fn double_click_interval_secs() -> f64 {
    let interval = autoreleasepool(|_| NSEvent::doubleClickInterval());
    if interval.is_finite() && interval > 0.0 && interval <= 5.0 {
        interval
    } else {
        FALLBACK_DOUBLE_CLICK_SECS
    }
}

#[inline]
fn is_keypad_usage(usage: u16) -> bool {
    matches!(
        usage,
        hid::KEY_KP_DIVIDE..=hid::KEY_KP_DECIMAL | hid::KEY_KP_EQUAL | hid::KEY_KP_COMMA
    )
}

#[inline]
fn set_default_mouse_subtype(ev: &CGEvent) {
    CGEvent::set_integer_value_field(
        Some(ev),
        CGEventField::MouseEventSubtype,
        i64::from(CGEventMouseSubtype::Default.0),
    );
}

#[inline]
fn stamp_and_post(ev: &CGEvent) {
    CGEvent::set_integer_value_field(
        Some(ev),
        CGEventField::EventSourceUserData,
        i64::from(SEAM_MAGIC),
    );
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(ev));
}

/// What a carried move takes over from the report it stands in for: the button the hand holds,
/// and the place the move starts from when that is known (global points).
type Carried = (Option<Button>, Option<(f64, f64)>);

impl MacInject {
    /// A relative move. `carried`: it stands in for a report of this Mac's own device
    /// ([`Inject::carry_local_move`]), with the button the hand holds and, when known, the
    /// place it starts from (global points).
    fn move_rel_as(
        &self,
        dx: f64,
        dy: f64,
        carried: Option<Carried>,
    ) -> MoveOutcome {
        ffi::ensure_current_thread_user_interactive_qos();

        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ensure_displays(false);
        let (cur_id, cur_x, cur_y) = st.ensure_cursor();
        let (cur_id, cur_x, cur_y) = match carried {
            Some((_, Some((gx, gy)))) => global_to_display_local(gx, gy, &st.displays, cur_id),
            _ => (cur_id, cur_x, cur_y),
        };
        let outcome = step_logical_cursor_checked(&st.displays, cur_id, cur_x, cur_y, dx, dy);
        st.cursor = Some((outcome.display_id, outcome.x, outcome.y));
        let (new_gx, new_gy) =
            display_local_to_global(&st.displays, outcome.display_id, outcome.x, outcome.y);

        let (ev_type, cg_btn, other_btn_num) =
            st.held_buttons.carried_move_event_spec(carried.and_then(|(drag, _)| drag));
        let mut flags = CGEventFlags::from_bits_retain(st.modifiers.cg_flags_bits(false));
        if carried.is_some() {
            // The move stands in for a report of this Mac's own device: the modifier keys the
            // hand holds here belong on it, as they were on the report.
            flags |= CGEventSource::flags_state(CGEventSourceStateID::HIDSystemState);
        }
        if let Some(ev) = CGEvent::new_mouse_event(
            st.source_ref(),
            ev_type,
            CGPoint::new(new_gx, new_gy),
            cg_btn,
        ) {
            if let Some(num) = other_btn_num {
                CGEvent::set_integer_value_field(
                    Some(&ev),
                    CGEventField::MouseEventButtonNumber,
                    num,
                );
            }
            set_default_mouse_subtype(&ev);
            let (delta_x, delta_y) = st.move_deltas.step(dx, dy);
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaX, delta_x);
            CGEvent::set_integer_value_field(Some(&ev), CGEventField::MouseEventDeltaY, delta_y);
            CGEvent::set_flags(Some(&ev), flags);
            crate::warp::crossing::PLACEMENT.posting(false);
            stamp_and_post(&ev);
        }

        outcome
    }
}

impl Inject for MacInject {
    fn move_rel(&self, dx: f64, dy: f64) {
        let _ = self.move_rel_checked(dx, dy);
    }

    fn move_rel_checked(&self, dx: f64, dy: f64) -> MoveOutcome {
        self.move_rel_as(dx, dy, None)
    }

    fn carry_local_move(
        &self,
        dx: f64,
        dy: f64,
        drag: Option<Button>,
        from: Option<(f64, f64)>,
    ) -> MoveOutcome {
        self.move_rel_as(dx, dy, Some((drag, from)))
    }

    fn move_abs(&self, display_id: u32, x: f64, y: f64) {
        self.place_absolute(display_id, x, y, true);
    }

    fn place_entry(&self, display_id: u32, x: f64, y: f64) -> bool {
        self.place_absolute(display_id, x, y, false)
    }

    fn button(&self, b: Button, down: bool) {
        ffi::ensure_current_thread_user_interactive_qos();

        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.ensure_displays(false);
        let (cur_id, cur_x, cur_y) = st.ensure_cursor();
        let (x, y) = display_local_to_global(&st.displays, cur_id, cur_x, cur_y);

        let click_state = if down {
            let now = Instant::now();
            let threshold = double_click_interval_secs();
            let count = match st.last_click {
                Some(prev)
                    if prev.button == b
                        && now.duration_since(prev.time).as_secs_f64() <= threshold
                        && (x - prev.x).hypot(y - prev.y) <= DOUBLE_CLICK_MAX_DIST_PT =>
                {
                    prev.count.saturating_add(1)
                }
                _ => 1,
            };
            st.last_click = Some(LastClick {
                button: b,
                time: now,
                x,
                y,
                count,
            });
            st.held_buttons.set(b, true, count);
            count
        } else {
            let count = st.held_buttons.release_click_count(b);
            st.held_buttons.set(b, false, count);
            count
        };

        let (ev_type, cg_btn, button_num) = match (b, down) {
            (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left, 0i64),
            (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left, 0i64),
            (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right, 1i64),
            (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right, 1i64),
            (Button::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center, 2i64),
            (Button::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center, 2i64),
            (Button::Back, true) => (CGEventType::OtherMouseDown, CGMouseButton(3), 3i64),
            (Button::Back, false) => (CGEventType::OtherMouseUp, CGMouseButton(3), 3i64),
            (Button::Forward, true) => (CGEventType::OtherMouseDown, CGMouseButton(4), 4i64),
            (Button::Forward, false) => (CGEventType::OtherMouseUp, CGMouseButton(4), 4i64),
        };

        let flags = CGEventFlags::from_bits_retain(st.modifiers.cg_flags_bits(false));
        let Some(ev) = CGEvent::new_mouse_event(
            st.source_ref(),
            ev_type,
            CGPoint::new(x, y),
            cg_btn,
        ) else {
            return;
        };

        if button_num >= 2 {
            CGEvent::set_integer_value_field(
                Some(&ev),
                CGEventField::MouseEventButtonNumber,
                button_num,
            );
        }
        set_default_mouse_subtype(&ev);
        CGEvent::set_integer_value_field(
            Some(&ev),
            CGEventField::MouseEventClickState,
            click_state,
        );
        CGEvent::set_flags(Some(&ev), flags);
        stamp_and_post(&ev);
    }

    fn wheel(&self, dx: f64, dy: f64, precise: bool) {
        self.scroll(ScrollEvent {
            dx: dx as f32,
            dy: dy as f32,
            precise,
            device: if precise {
                PointerDevice::Trackpad
            } else {
                PointerDevice::Mouse
            },
            phase: ScrollPhase::None,
            momentum: MomentumPhase::None,
        });
    }

    fn scroll(&self, ev: ScrollEvent) {
        ffi::ensure_current_thread_user_interactive_qos();

        let need_timer = {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let plan = st.scroll.process(ev, Instant::now());
            for op in plan.ops[..plan.len].iter().flatten() {
                st.post_scroll_op(*op);
            }
            st.scroll_end_deadline = plan.idle_end_deadline;
            plan.idle_end_deadline.is_some()
        };

        if need_timer {
            self.ensure_scroll_timer_thread();
            self.shared.scroll_cvar.notify_one();
        }
    }

    fn key(&self, usage: u16, down: bool) {
        self.inject_key(usage, down, false);
    }

    fn key_repeat(&self, usage: u16) {
        self.inject_key(usage, true, true);
    }

    fn keep_remainders(&self, on: bool) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        st.move_deltas.set_keep(on);
        st.scroll.set_keep(on);
    }

    fn cursor_pos(&self) -> (u32, f64, f64) {
        let (gx, gy) = query_os_cursor_global().unwrap_or((0.0, 0.0));
        let displays = active_display_rects();
        global_to_display_local(gx, gy, &displays, CGMainDisplayID())
    }
}
