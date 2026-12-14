//! Injection in a Wayland session: a virtual pointer and a virtual keyboard through `/dev/uinput`.
//!
//! A Wayland compositor gives a program no way to inject input without a dialog at every start,
//! and no way at all on some desktops. A kernel input device works on every compositor, because
//! to the compositor it is hardware. The price is one permission: the user's session must be
//! allowed to open `/dev/uinput`, which the udev rule shipped with the packages grants to the
//! person at the screen (`packaging/linux/60-seam-uinput.rules`).
//!
//! The pointer is an *absolute* device, like the tablet of a virtual machine: every event says
//! where the pointer is, as a fraction of the whole desktop. A Wayland session never tells a
//! program where the pointer is, so Seam keeps its own position and each event places the pointer
//! exactly there, however the compositor accelerates relative devices.
//!
//! What happens when Seam dies: the kernel closes the device (a crash or a kill does that too) and
//! removes it. A reader may never get to read a release written just before, because the kernel
//! refuses reads from a removed device; it is libinput, through which every compositor reads
//! input, that reports each key and button of a removed device as released. The tests check both
//! halves on a real kernel with a real libinput.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result};
use evdev::uinput::VirtualDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSet, BusType, EventType, InputEvent, InputId, KeyCode, RelativeAxisCode,
    UinputAbsSetup,
};
use seam_proto::keymap::{self, EVDEV_HID_TABLE};
use seam_proto::{Button, DisplayInfo, PointerDevice, ScrollEvent};

use super::logic::{abs_axis_position, button_to_evdev, desktop_bounds, display_rects, WheelSteps, ABS_AXIS_MAX};
use crate::macos::logic::{display_local_to_global, step_logical_cursor_checked, DisplayRect};
use crate::{Inject, MoveOutcome};

/// Where the current monitor layout comes from (the Wayland output list).
pub(crate) type DisplaySource = Arc<dyn Fn() -> Vec<DisplayInfo> + Send + Sync>;

pub(crate) const POINTER_NAME: &str = "Seam virtual pointer";
pub(crate) const KEYBOARD_NAME: &str = "Seam virtual keyboard";

/// Can this process open `/dev/uinput`? Opens and closes it; creates nothing.
pub(crate) fn available() -> bool {
    std::fs::OpenOptions::new().write(true).open("/dev/uinput").is_ok()
}

fn build_pointer() -> Result<VirtualDevice> {
    let mut buttons = AttributeSet::<KeyCode>::new();
    for button in [Button::Left, Button::Right, Button::Middle, Button::Back, Button::Forward] {
        buttons.insert(KeyCode::new(button_to_evdev(button)));
    }
    let mut wheels = AttributeSet::<RelativeAxisCode>::new();
    wheels.insert(RelativeAxisCode::REL_WHEEL);
    wheels.insert(RelativeAxisCode::REL_HWHEEL);
    wheels.insert(RelativeAxisCode::REL_WHEEL_HI_RES);
    wheels.insert(RelativeAxisCode::REL_HWHEEL_HI_RES);
    let axis = |code| UinputAbsSetup::new(code, AbsInfo::new(0, 0, ABS_AXIS_MAX, 0, 0, 0));
    VirtualDevice::builder()
        .context("open /dev/uinput")?
        .name(POINTER_NAME)
        .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x5345, 0x0001, 1))
        .with_keys(&buttons)?
        .with_relative_axes(&wheels)?
        .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_X))?
        .with_absolute_axis(&axis(AbsoluteAxisCode::ABS_Y))?
        .build()
        .context("create the virtual pointer")
}

fn build_keyboard() -> Result<VirtualDevice> {
    let mut keys = AttributeSet::<KeyCode>::new();
    for &(code, _) in EVDEV_HID_TABLE {
        keys.insert(KeyCode::new(code));
    }
    VirtualDevice::builder()
        .context("open /dev/uinput")?
        .name(KEYBOARD_NAME)
        .input_id(InputId::new(BusType::BUS_VIRTUAL, 0x5345, 0x0002, 1))
        .with_keys(&keys)?
        .build()
        .context("create the virtual keyboard")
}

struct State {
    pointer: VirtualDevice,
    keyboard: VirtualDevice,
    /// Where Seam believes the pointer is. Nothing in a Wayland session can confirm it.
    cursor: Option<(u32, f64, f64)>,
    /// The axis values of the last position event, which is what the kernel remembers.
    last_axes: Option<(i32, i32)>,
    keys: BTreeSet<u16>,
    buttons: BTreeSet<u16>,
    wheel_fine: WheelSteps,
    wheel_notch: WheelSteps,
}

pub struct UinputInject {
    displays: DisplaySource,
    state: Mutex<State>,
    healthy: AtomicBool,
}

impl UinputInject {
    pub(crate) fn new(displays: DisplaySource) -> Result<Self> {
        Ok(Self {
            displays,
            state: Mutex::new(State {
                pointer: build_pointer()?,
                keyboard: build_keyboard()?,
                cursor: None,
                last_axes: None,
                keys: BTreeSet::new(),
                buttons: BTreeSet::new(),
                wheel_fine: WheelSteps::new(1.0),
                wheel_notch: WheelSteps::new(120.0),
            }),
            healthy: AtomicBool::new(true),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn rects(&self) -> Vec<DisplayRect> {
        display_rects(&(self.displays)())
    }

    fn note(&self, result: std::io::Result<()>) {
        self.healthy.store(result.is_ok(), Ordering::Release);
    }

    fn current(state: &mut State, rects: &[DisplayRect]) -> (u32, f64, f64) {
        if let Some(cursor) = state.cursor {
            if rects.iter().any(|d| d.id == cursor.0) {
                return cursor;
            }
        }
        // Never placed yet, or its display is gone: the middle of the primary display.
        let cursor = rects
            .iter()
            .find(|d| d.primary)
            .or(rects.first())
            .map_or((0, 0.0, 0.0), |d| (d.id, (d.w / 2.0).floor(), (d.h / 2.0).floor()));
        state.cursor = Some(cursor);
        cursor
    }

    /// `entry`: the pointer comes from another computer, so this computer's own mouse may have
    /// moved it away since Seam last placed it.
    fn place(&self, state: &mut State, rects: &[DisplayRect], display_id: u32, x: f64, y: f64, entry: bool) -> bool {
        let Some(bounds) = desktop_bounds(rects) else { return false };
        if !rects.iter().any(|d| d.id == display_id) {
            return false;
        }
        let point = display_local_to_global(rects, display_id, x, y);
        let (ax, ay) = abs_axis_position(point, bounds);
        if entry && state.last_axes == Some((ax, ay)) {
            // The kernel passes on only axis values that changed, so the very point this device
            // reported last would reach nobody and the pointer would stay where the local mouse
            // left it. One step aside first (a small fraction of a pixel), as a report of its own.
            let aside = if ax < ABS_AXIS_MAX { ax + 1 } else { ax - 1 };
            let _ = state.pointer.emit(&[InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, aside)]);
        }
        state.last_axes = Some((ax, ay));
        let events = [
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, ax),
            InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_Y.0, ay),
        ];
        let result = state.pointer.emit(&events);
        let sent = result.is_ok();
        self.note(result);
        state.cursor = Some((display_id, x, y));
        sent
    }
}

impl Inject for UinputInject {
    fn input_ready(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    fn move_rel(&self, dx: f64, dy: f64) {
        let _ = self.move_rel_checked(dx, dy);
    }

    fn move_rel_checked(&self, dx: f64, dy: f64) -> MoveOutcome {
        let rects = self.rects();
        let mut state = self.lock();
        let (id, x, y) = Self::current(&mut state, &rects);
        let outcome = step_logical_cursor_checked(&rects, id, x, y, dx, dy);
        self.place(&mut state, &rects, outcome.display_id, outcome.x, outcome.y, false);
        outcome
    }

    fn move_abs(&self, display_id: u32, x: f64, y: f64) {
        let _ = self.place_entry(display_id, x, y);
    }

    fn place_entry(&self, display_id: u32, x: f64, y: f64) -> bool {
        let rects = self.rects();
        let mut state = self.lock();
        self.place(&mut state, &rects, display_id, x, y, true)
    }

    fn button(&self, b: Button, down: bool) {
        let code = button_to_evdev(b);
        let mut state = self.lock();
        if down {
            state.buttons.insert(code);
        } else {
            state.buttons.remove(&code);
        }
        let result = state.pointer.emit(&[InputEvent::new(EventType::KEY.0, code, i32::from(down))]);
        self.note(result);
    }

    fn wheel(&self, dx: f64, dy: f64, precise: bool) {
        let mut state = self.lock();
        // 120ths of a notch for programs that scroll smoothly, whole notches for those that do not.
        let (fine_x, fine_y) = state.wheel_fine.push(dx, dy, precise);
        let (notch_x, notch_y) = state.wheel_notch.push(dx, dy, precise);
        let mut events = Vec::with_capacity(4);
        let mut add = |code: RelativeAxisCode, value: i32| {
            if value != 0 {
                events.push(InputEvent::new(EventType::RELATIVE.0, code.0, value));
            }
        };
        add(RelativeAxisCode::REL_WHEEL_HI_RES, fine_y);
        add(RelativeAxisCode::REL_WHEEL, notch_y);
        add(RelativeAxisCode::REL_HWHEEL_HI_RES, fine_x);
        add(RelativeAxisCode::REL_HWHEEL, notch_x);
        if !events.is_empty() {
            let result = state.pointer.emit(&events);
            self.note(result);
        }
    }

    fn scroll(&self, ev: ScrollEvent) {
        let precise = ev.precise || ev.device == PointerDevice::Trackpad;
        self.wheel(f64::from(ev.dx), f64::from(ev.dy), precise);
    }

    fn key(&self, usage: u16, down: bool) {
        let Some(code) = keymap::hid_to_evdev(usage) else { return };
        let mut state = self.lock();
        if down {
            state.keys.insert(code);
        } else {
            state.keys.remove(&code);
        }
        let result = state.keyboard.emit(&[InputEvent::new(EventType::KEY.0, code, i32::from(down))]);
        self.note(result);
    }

    /// The compositor and its clients repeat a held key themselves.
    fn key_repeat(&self, _usage: u16) {}

    fn cursor_pos(&self) -> (u32, f64, f64) {
        let rects = self.rects();
        let mut state = self.lock();
        Self::current(&mut state, &rects)
    }
}

impl Drop for UinputInject {
    fn drop(&mut self) {
        let mut state = self.lock();
        let keys: Vec<InputEvent> = std::mem::take(&mut state.keys)
            .into_iter()
            .map(|code| InputEvent::new(EventType::KEY.0, code, 0))
            .collect();
        let buttons: Vec<InputEvent> = std::mem::take(&mut state.buttons)
            .into_iter()
            .map(|code| InputEvent::new(EventType::KEY.0, code, 0))
            .collect();
        if !keys.is_empty() {
            let _ = state.keyboard.emit(&keys);
        }
        if !buttons.is_empty() {
            let _ = state.pointer.emit(&buttons);
        }
    }
}

#[cfg(test)]
mod tests;
