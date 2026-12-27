//! Platform-independent pure logic for the macOS backend.
//!
//! Compiled on both macOS (`target_os = "macos"`) and during unit tests on any host OS
//! (`cfg(test)`) so all state machines, bitsets, and multi-monitor geometry can be exhaustively
//! verified with `cargo test -p seam-platform` even on Windows/Linux.

use std::cmp::Reverse;
use std::time::{Duration, Instant};

use seam_proto::keymap::{self, hid};
use seam_proto::{Button, DisplayInfo, MomentumPhase, PointerDevice, ScrollEvent, ScrollPhase};

use crate::remainder::whole_steps;
use crate::{BlockedEdge, CapturedEvent, DisplayPosition, MoveOutcome};

pub(crate) fn report_gap_us(previous: Option<(u64, Instant)>, epoch: u64, at: Instant) -> u64 {
    // A jump or bounce can start a new grab without any local motion in between.
    previous
        .filter(|(last_epoch, _)| *last_epoch == epoch)
        .map_or(0, |(_, prev)| at.duration_since(prev).as_micros() as u64)
}

#[test]
fn input_gauges_gap_stays_within_one_grab() {
    let first = Instant::now();
    let next = first + Duration::from_millis(40);
    assert_eq!(report_gap_us(None, 1, first), 0);
    assert_eq!(report_gap_us(Some((1, first)), 1, next), 40_000);
    assert_eq!(report_gap_us(Some((1, first)), 3, next), 0);
}

/// Process-wide setting for warps, separate from the injector's event source.
#[derive(Clone, Copy)]
pub(crate) enum Suppression {
    Return,
    Always,
    Off,
}

#[derive(Clone, Copy)]
pub(crate) enum CursorAction {
    Park,
    Release,
    Repair,
}

impl Suppression {
    pub(crate) fn parse(value: Option<&str>) -> Self {
        match value.map(str::trim) {
            Some("always") => Self::Always,
            Some("off") => Self::Off,
            _ => Self::Return,
        }
    }

    pub(crate) fn seconds(self, action: CursorAction) -> Option<f64> {
        match (self, action) {
            (Self::Off, _) => None,
            // A previous release can have left this process at zero. Restore before
            // every warp, including one made by drift, the watchdog or a system event.
            (Self::Return, CursorAction::Park) => Some(0.25),
            _ => Some(0.0),
        }
    }
}

#[test]
fn input_gauges_suppression_is_restored_on_every_park() {
    use CursorAction::*;
    let cycle = |value| {
        let mode = Suppression::parse(value);
        [Park, Release, Repair, Park, Park].map(|action| mode.seconds(action))
    };
    let normal = [Some(0.25), Some(0.0), Some(0.0), Some(0.25), Some(0.25)];
    assert_eq!(cycle(None), normal);
    assert_eq!(cycle(Some("return")), normal);
    assert_eq!(cycle(Some("unknown")), normal);
    assert_eq!(cycle(Some("always")), [Some(0.0); 5]);
    assert_eq!(cycle(Some("off")), [None; 5]);
}

// Device-dependent modifier flag bitmasks from `<IOKit/hidsystem/IOLLEvent.h>`.
pub(crate) const NX_DEVICELCTLKEYMASK: u64 = 0x0000_0001;
pub(crate) const NX_DEVICELSHIFTKEYMASK: u64 = 0x0000_0002;
pub(crate) const NX_DEVICERSHIFTKEYMASK: u64 = 0x0000_0004;
pub(crate) const NX_DEVICELCMDKEYMASK: u64 = 0x0000_0008;
pub(crate) const NX_DEVICERCMDKEYMASK: u64 = 0x0000_0010;
pub(crate) const NX_DEVICELALTKEYMASK: u64 = 0x0000_0020;
pub(crate) const NX_DEVICERALTKEYMASK: u64 = 0x0000_0040;
pub(crate) const NX_DEVICERCTLKEYMASK: u64 = 0x0000_2000;

// Device-independent `CGEventFlags` bitmasks from `<CoreGraphics/CGEventTypes.h>`.
// Compile-time assertions in `macos/capture.rs` verify these match `objc2_core_graphics::CGEventFlags`.
pub(crate) const CG_FLAG_MASK_ALPHA_SHIFT: u64 = 0x0001_0000;
pub(crate) const CG_FLAG_MASK_SHIFT: u64 = 0x0002_0000;
pub(crate) const CG_FLAG_MASK_CONTROL: u64 = 0x0004_0000;
pub(crate) const CG_FLAG_MASK_ALTERNATE: u64 = 0x0008_0000;
pub(crate) const CG_FLAG_MASK_COMMAND: u64 = 0x0010_0000;
pub(crate) const CG_FLAG_MASK_NUMERIC_PAD: u64 = 0x0020_0000;

/// macOS `kVK_Escape` virtual keycode.
pub(crate) const KVK_ESCAPE: u16 = 0x35;
/// macOS `kVK_CapsLock` virtual keycode.
pub(crate) const KVK_CAPS_LOCK: u16 = 0x39;

/// Incoming discrete scroll notch units per macOS line.
pub(crate) const NOTCHES_PER_LINE: f64 = 120.0;
/// Logical pixels per macOS line when converting a continuous mouse scroll (`Mouse` + `precise`)
/// into discrete wheel lines so third-party mouse tools still classify it as a mouse.
pub(crate) const MOUSE_PRECISE_PIXELS_PER_LINE: f64 = 10.0;
/// Idle duration after which fractional scroll remainders are cleared.
pub(crate) const SCROLL_REMAINDER_IDLE: Duration = Duration::from_millis(250);
/// Idle duration after which a synthesized trackpad scroll gesture emits `ScrollPhase::Ended`.
pub(crate) const TRACKPAD_SYNTH_IDLE: Duration = Duration::from_millis(80);

// CoreGraphics `CGScrollPhase` values (`kCGScrollWheelEventScrollPhase`, field 99).
// Compile-time assertions in `macos/capture.rs` and `macos/inject.rs` verify these match the SDK.
pub(crate) const CG_SCROLL_PHASE_NONE: i64 = 0;
pub(crate) const CG_SCROLL_PHASE_BEGAN: i64 = 1;
pub(crate) const CG_SCROLL_PHASE_CHANGED: i64 = 2;
pub(crate) const CG_SCROLL_PHASE_ENDED: i64 = 4;
pub(crate) const CG_SCROLL_PHASE_CANCELLED: i64 = 8;
pub(crate) const CG_SCROLL_PHASE_MAY_BEGIN: i64 = 128;

// CoreGraphics `CGMomentumScrollPhase` values (`kCGScrollWheelEventMomentumPhase`, field 123).
pub(crate) const CG_MOMENTUM_PHASE_NONE: i64 = 0;
pub(crate) const CG_MOMENTUM_PHASE_BEGIN: i64 = 1;
pub(crate) const CG_MOMENTUM_PHASE_CONTINUE: i64 = 2;
pub(crate) const CG_MOMENTUM_PHASE_END: i64 = 3;

// CoreGraphics `CGEventMouseSubtype::Default` (`kCGMouseEventSubtype`, field 7).
#[cfg(target_os = "macos")]
pub(crate) const CG_MOUSE_SUBTYPE_DEFAULT: i64 = 0;

/// Maximum stacked watchdog `CGDisplayHideCursor` re-hides allowed before capping, ensuring
/// unbounded refcount growth cannot happen even if a future macOS breaks `CGCursorIsVisible`.
pub(crate) const MAX_WATCHDOG_HIDE_STACK: u32 = 16;

/// Pointer drift tolerance (in Quartz points) from the parked center while grabbed before
/// re-asserting dissociation + parking. Sized to 8 pt so Retina rounding or display clamping
/// never triggers false periodic watchdog re-parks.
pub(crate) const GRAB_PARK_DRIFT_TOLERANCE_PT: f64 = 8.0;

// Internal modifier bit positions matching HID usages `0xE0..=0xE7`.
const MOD_BIT_LCTRL: u8 = 1 << 0;
const MOD_BIT_LSHIFT: u8 = 1 << 1;
const MOD_BIT_LALT: u8 = 1 << 2;
const MOD_BIT_LGUI: u8 = 1 << 3;
const MOD_BIT_RCTRL: u8 = 1 << 4;
const MOD_BIT_RSHIFT: u8 = 1 << 5;
const MOD_BIT_RALT: u8 = 1 << 6;
const MOD_BIT_RGUI: u8 = 1 << 7;

// ---------------------------------------------------------------------------
// FlagsChanged modifier decoder & emergency hotkey chord detection
// ---------------------------------------------------------------------------

/// Modifier key metadata used to derive press/release from `kCGEventFlagsChanged`.
#[derive(Clone, Copy)]
struct ModifierSpec {
    hid_usage: u16,
    bit_index: u8,
    device_mask: u64,
    family_device_mask: u64,
    generic_flag: u64,
}

/// Look up modifier metadata for a macOS `kVK_*` modifier keycode (`0x36..=0x3E`, excluding CapsLock).
const fn modifier_spec_for_keycode(keycode: u16) -> Option<ModifierSpec> {
    match keycode {
        0x3B => Some(ModifierSpec {
            hid_usage: hid::KEY_LEFT_CONTROL,
            bit_index: 0,
            device_mask: NX_DEVICELCTLKEYMASK,
            family_device_mask: NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK,
            generic_flag: CG_FLAG_MASK_CONTROL,
        }),
        0x3E => Some(ModifierSpec {
            hid_usage: hid::KEY_RIGHT_CONTROL,
            bit_index: 4,
            device_mask: NX_DEVICERCTLKEYMASK,
            family_device_mask: NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK,
            generic_flag: CG_FLAG_MASK_CONTROL,
        }),
        0x38 => Some(ModifierSpec {
            hid_usage: hid::KEY_LEFT_SHIFT,
            bit_index: 1,
            device_mask: NX_DEVICELSHIFTKEYMASK,
            family_device_mask: NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK,
            generic_flag: CG_FLAG_MASK_SHIFT,
        }),
        0x3C => Some(ModifierSpec {
            hid_usage: hid::KEY_RIGHT_SHIFT,
            bit_index: 5,
            device_mask: NX_DEVICERSHIFTKEYMASK,
            family_device_mask: NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK,
            generic_flag: CG_FLAG_MASK_SHIFT,
        }),
        0x3A => Some(ModifierSpec {
            hid_usage: hid::KEY_LEFT_ALT,
            bit_index: 2,
            device_mask: NX_DEVICELALTKEYMASK,
            family_device_mask: NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK,
            generic_flag: CG_FLAG_MASK_ALTERNATE,
        }),
        0x3D => Some(ModifierSpec {
            hid_usage: hid::KEY_RIGHT_ALT,
            bit_index: 6,
            device_mask: NX_DEVICERALTKEYMASK,
            family_device_mask: NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK,
            generic_flag: CG_FLAG_MASK_ALTERNATE,
        }),
        0x37 => Some(ModifierSpec {
            hid_usage: hid::KEY_LEFT_GUI,
            bit_index: 3,
            device_mask: NX_DEVICELCMDKEYMASK,
            family_device_mask: NX_DEVICELCMDKEYMASK | NX_DEVICERCMDKEYMASK,
            generic_flag: CG_FLAG_MASK_COMMAND,
        }),
        0x36 => Some(ModifierSpec {
            hid_usage: hid::KEY_RIGHT_GUI,
            bit_index: 7,
            device_mask: NX_DEVICERCMDKEYMASK,
            family_device_mask: NX_DEVICELCMDKEYMASK | NX_DEVICERCMDKEYMASK,
            generic_flag: CG_FLAG_MASK_COMMAND,
        }),
        _ => None,
    }
}

/// Derive a `0xE0..=0xE7` bitmask from a raw `CGEventFlags` bitfield, falling back to the
/// left-side generic modifier bit if a family's generic flag is set without device-dependent bits.
const fn held_mask_from_raw_flags(raw: u64) -> u8 {
    let mut held_mask = 0u8;

    let ctrl_dev = raw & (NX_DEVICELCTLKEYMASK | NX_DEVICERCTLKEYMASK);
    if ctrl_dev != 0 {
        if (raw & NX_DEVICELCTLKEYMASK) != 0 {
            held_mask |= MOD_BIT_LCTRL;
        }
        if (raw & NX_DEVICERCTLKEYMASK) != 0 {
            held_mask |= MOD_BIT_RCTRL;
        }
    } else if (raw & CG_FLAG_MASK_CONTROL) != 0 {
        held_mask |= MOD_BIT_LCTRL;
    }

    let shift_dev = raw & (NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK);
    if shift_dev != 0 {
        if (raw & NX_DEVICELSHIFTKEYMASK) != 0 {
            held_mask |= MOD_BIT_LSHIFT;
        }
        if (raw & NX_DEVICERSHIFTKEYMASK) != 0 {
            held_mask |= MOD_BIT_RSHIFT;
        }
    } else if (raw & CG_FLAG_MASK_SHIFT) != 0 {
        held_mask |= MOD_BIT_LSHIFT;
    }

    let alt_dev = raw & (NX_DEVICELALTKEYMASK | NX_DEVICERALTKEYMASK);
    if alt_dev != 0 {
        if (raw & NX_DEVICELALTKEYMASK) != 0 {
            held_mask |= MOD_BIT_LALT;
        }
        if (raw & NX_DEVICERALTKEYMASK) != 0 {
            held_mask |= MOD_BIT_RALT;
        }
    } else if (raw & CG_FLAG_MASK_ALTERNATE) != 0 {
        held_mask |= MOD_BIT_LALT;
    }

    let cmd_dev = raw & (NX_DEVICELCMDKEYMASK | NX_DEVICERCMDKEYMASK);
    if cmd_dev != 0 {
        if (raw & NX_DEVICELCMDKEYMASK) != 0 {
            held_mask |= MOD_BIT_LGUI;
        }
        if (raw & NX_DEVICERCMDKEYMASK) != 0 {
            held_mask |= MOD_BIT_RGUI;
        }
    } else if (raw & CG_FLAG_MASK_COMMAND) != 0 {
        held_mask |= MOD_BIT_LGUI;
    }

    held_mask
}

/// Pure state tracker for decoding macOS `kCGEventFlagsChanged` into discrete HID modifier
/// press/release transitions and CapsLock toggle taps.
///
/// Maintained continuously across both Local and grabbed modes so emergency hotkey detection
/// works reliably even when modifiers were pressed before crossing or suppressed after crossing.
pub(crate) struct FlagsDecoder {
    /// Bitmask of currently pressed HID modifiers (`bit 0..7` = `0xE0..=0xE7`).
    held_mask: u8,
    /// Last observed `CGEventFlags` raw bitfield.
    prev_flags: u64,
    /// Last observed `MaskAlphaShift` (CapsLock latch) state.
    prev_alpha_shift: bool,
}

impl FlagsDecoder {
    pub(crate) fn new(initial_flags: u64) -> Self {
        Self {
            held_mask: held_mask_from_raw_flags(initial_flags),
            prev_flags: initial_flags,
            prev_alpha_shift: (initial_flags & CG_FLAG_MASK_ALPHA_SHIFT) != 0,
        }
    }

    /// Re-synchronize tracked modifier state from live HID flags (e.g. after tap timeout).
    pub(crate) fn resync_from_flags(&mut self, live_flags: u64) {
        self.held_mask = held_mask_from_raw_flags(live_flags);
        self.prev_flags = live_flags;
        self.prev_alpha_shift = (live_flags & CG_FLAG_MASK_ALPHA_SHIFT) != 0;
    }

    /// Current `0xE0..=0xE7` held modifier bitmask.
    #[inline]
    pub(crate) fn held_mask(&self) -> u8 {
        self.held_mask
    }

    /// Returns `true` if `keycode` is `kVK_Escape` and `Ctrl + Option(Alt) + Shift` are all
    /// active, combining our continuously tracked `FlagsChanged` state (valid in both Local and
    /// grabbed modes) with the live event's `CGEventFlags`.
    #[inline]
    pub(crate) fn is_emergency_hotkey(&self, keycode: u16, event_flags_bits: u64) -> bool {
        if keycode != KVK_ESCAPE {
            return false;
        }
        let ctrl = (self.held_mask & (MOD_BIT_LCTRL | MOD_BIT_RCTRL)) != 0
            || (event_flags_bits & CG_FLAG_MASK_CONTROL) != 0;
        let alt = (self.held_mask & (MOD_BIT_LALT | MOD_BIT_RALT)) != 0
            || (event_flags_bits & CG_FLAG_MASK_ALTERNATE) != 0;
        let shift = (self.held_mask & (MOD_BIT_LSHIFT | MOD_BIT_RSHIFT)) != 0
            || (event_flags_bits & CG_FLAG_MASK_SHIFT) != 0;
        ctrl && alt && shift
    }

    /// Decode a `FlagsChanged` event into up to 2 [`CapturedEvent::Key`] events (1 for standard
    /// modifiers, 2 `[down, up]` for a CapsLock toggle).
    pub(crate) fn decode(
        &mut self,
        keycode: u16,
        raw: u64,
    ) -> ([Option<CapturedEvent>; 2], usize) {
        let prev_raw = self.prev_flags;
        self.prev_flags = raw;

        if keycode == KVK_CAPS_LOCK {
            let alpha_now = (raw & CG_FLAG_MASK_ALPHA_SHIFT) != 0;
            if alpha_now != self.prev_alpha_shift {
                self.prev_alpha_shift = alpha_now;
                // Emit a full press+release tap so remote hosts toggle CapsLock once cleanly
                // without ever thinking CapsLock is stuck down.
                return (
                    [
                        Some(CapturedEvent::Key {
                            usage: hid::KEY_CAPS_LOCK,
                            down: true,
                        }),
                        Some(CapturedEvent::Key {
                            usage: hid::KEY_CAPS_LOCK,
                            down: false,
                        }),
                    ],
                    2,
                );
            }
            return ([None, None], 0);
        }

        // Keep `prev_alpha_shift` synchronized even if CapsLock changed outside our tap.
        self.prev_alpha_shift = (raw & CG_FLAG_MASK_ALPHA_SHIFT) != 0;

        let Some(spec) = modifier_spec_for_keycode(keycode) else {
            return ([None, None], 0);
        };

        // Prefer the left/right device-dependent mask (`NX_DEVICE*`) whenever either bit in that
        // modifier family is present in the current or previous flags; this accurately handles
        // holding both Left and Right Shift simultaneously. Fall back to the generic mask if a
        // synthetic/third-party source omitted device-dependent bits.
        let use_device_bits = ((raw | prev_raw) & spec.family_device_mask) != 0;
        let is_down = if use_device_bits {
            (raw & spec.device_mask) != 0
        } else {
            (raw & spec.generic_flag) != 0
        };

        let bit = 1u8 << spec.bit_index;
        let was_down = (self.held_mask & bit) != 0;
        if is_down == was_down {
            return ([None, None], 0);
        }

        if is_down {
            self.held_mask |= bit;
        } else {
            self.held_mask &= !bit;
        }

        (
            [
                Some(CapturedEvent::Key {
                    usage: spec.hid_usage,
                    down: is_down,
                }),
                None,
            ],
            1,
        )
    }
}

// ---------------------------------------------------------------------------
// Local pass-through key/button tracker (prevents stuck keys/buttons on grab)
// ---------------------------------------------------------------------------

/// Routing decision for a captured key or mouse button event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PassThroughDecision {
    /// Release belonged to a key/button passed through to macOS before grab:
    /// let the session consume it if it already released the input at the crossing.
    PassThroughReleaseLocally,
    /// Hardware key auto-repeat for a key still passed through locally before grab:
    /// suppress locally and do NOT forward to the sink (prevents stuck key on remote).
    SuppressLocalAutoRepeat,
    /// Forward the event to the sink normally, then call `record_*_outcome` with whether the
    /// event was actually suppressed locally.
    ForwardToSink,
}

/// Fixed-size zero-allocation bitset tracking which HID keys (`0x00..=0xFF`, including modifiers
/// `0xE0..=0xE7`) and mouse buttons were passed through to the local OS as pressed (`down = true`).
///
/// While grabbed, if the user releases a key or button that was pressed locally before crossing
/// to a remote host, that release is passed through to macOS (and not forwarded to the remote
/// sink) so the local OS never gets stuck with a held key, modifier, or drag button.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LocalPassThroughTracker {
    keys: [u64; 4],
    /// HID keys whose fresh (non-autorepeat) press was suppressed/forwarded while grabbed.
    /// Stray macOS `is_autorepeat` events for keys NOT in this bitset are suppressed rather than
    /// forwarded (prevents spurious `FocusTake` when `combine_devices == false`).
    grabbed_keys: [u64; 4],
    buttons: u8,
}

impl LocalPassThroughTracker {
    pub(crate) const fn new() -> Self {
        Self {
            keys: [0; 4],
            grabbed_keys: [0; 4],
            buttons: 0,
        }
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    #[inline]
    pub(crate) fn clear_grabbed_keys(&mut self) {
        self.grabbed_keys = [0; 4];
    }

    #[inline]
    fn is_grabbed_key_held(&self, usage: u16) -> bool {
        let idx = usize::from(usage);
        if idx >= 256 {
            return false;
        }
        (self.grabbed_keys[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    fn set_grabbed_key(&mut self, usage: u16, held: bool) {
        let idx = usize::from(usage);
        if idx >= 256 {
            return;
        }
        let mask = 1u64 << (idx & 63);
        if held {
            self.grabbed_keys[idx >> 6] |= mask;
        } else {
            self.grabbed_keys[idx >> 6] &= !mask;
        }
    }

    #[inline]
    const fn button_bit(button: Button) -> u8 {
        match button {
            Button::Left => 1 << 0,
            Button::Right => 1 << 1,
            Button::Middle => 1 << 2,
            Button::Back => 1 << 3,
            Button::Forward => 1 << 4,
        }
    }

    /// Seed modifier usages `0xE0..=0xE7` from an initial `FlagsDecoder::held_mask()`.
    pub(crate) fn seed_modifiers(&mut self, held_mod_mask: u8) {
        const MOD_USAGES: [(u8, u16); 8] = [
            (MOD_BIT_LCTRL, hid::KEY_LEFT_CONTROL),
            (MOD_BIT_LSHIFT, hid::KEY_LEFT_SHIFT),
            (MOD_BIT_LALT, hid::KEY_LEFT_ALT),
            (MOD_BIT_LGUI, hid::KEY_LEFT_GUI),
            (MOD_BIT_RCTRL, hid::KEY_RIGHT_CONTROL),
            (MOD_BIT_RSHIFT, hid::KEY_RIGHT_SHIFT),
            (MOD_BIT_RALT, hid::KEY_RIGHT_ALT),
            (MOD_BIT_RGUI, hid::KEY_RIGHT_GUI),
        ];
        for (bit, usage) in MOD_USAGES {
            if (held_mod_mask & bit) != 0 {
                self.set_key(usage, true);
            }
        }
    }

    #[inline]
    pub(crate) fn is_key_held(&self, usage: u16) -> bool {
        let idx = usize::from(usage);
        if idx >= 256 {
            return false;
        }
        (self.keys[idx >> 6] & (1u64 << (idx & 63))) != 0
    }

    #[inline]
    pub(crate) fn set_key(&mut self, usage: u16, held: bool) {
        let idx = usize::from(usage);
        if idx >= 256 {
            return;
        }
        let mask = 1u64 << (idx & 63);
        if held {
            self.keys[idx >> 6] |= mask;
        } else {
            self.keys[idx >> 6] &= !mask;
        }
    }

    #[inline]
    fn take_key(&mut self, usage: u16) -> bool {
        let idx = usize::from(usage);
        if idx >= 256 {
            return false;
        }
        let mask = 1u64 << (idx & 63);
        let word = &mut self.keys[idx >> 6];
        let was_set = (*word & mask) != 0;
        *word &= !mask;
        was_set
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn is_button_held(&self, button: Button) -> bool {
        (self.buttons & Self::button_bit(button)) != 0
    }

    #[inline]
    pub(crate) fn set_button(&mut self, button: Button, held: bool) {
        let bit = Self::button_bit(button);
        if held {
            self.buttons |= bit;
        } else {
            self.buttons &= !bit;
        }
    }

    #[inline]
    fn take_button(&mut self, button: Button) -> bool {
        let bit = Self::button_bit(button);
        let was_set = (self.buttons & bit) != 0;
        self.buttons &= !bit;
        was_set
    }

    /// Decide how to route a key event (`KeyDown`/`KeyUp` or modifier `FlagsChanged`).
    pub(crate) fn decide_key(
        &mut self,
        usage: u16,
        down: bool,
        is_autorepeat: bool,
        grabbed: bool,
    ) -> PassThroughDecision {
        if !down {
            self.set_grabbed_key(usage, false);
            if grabbed && self.take_key(usage) {
                return PassThroughDecision::PassThroughReleaseLocally;
            }
            self.set_key(usage, false);
            return PassThroughDecision::ForwardToSink;
        }

        if grabbed && is_autorepeat && (self.is_key_held(usage) || !self.is_grabbed_key_held(usage))
        {
            return PassThroughDecision::SuppressLocalAutoRepeat;
        }

        PassThroughDecision::ForwardToSink
    }

    /// Record whether a key event forwarded to the sink was suppressed (`true`) or passed through
    /// to the local OS (`false`).
    #[inline]
    pub(crate) fn record_key_outcome(&mut self, usage: u16, down: bool, suppressed: bool) {
        if down {
            self.set_key(usage, !suppressed);
            self.set_grabbed_key(usage, suppressed);
        } else {
            self.set_key(usage, false);
            self.set_grabbed_key(usage, false);
        }
    }

    /// Decide how to route a mouse button event.
    pub(crate) fn decide_button(
        &mut self,
        button: Button,
        down: bool,
        grabbed: bool,
    ) -> PassThroughDecision {
        if !down {
            if grabbed && self.take_button(button) {
                return PassThroughDecision::PassThroughReleaseLocally;
            }
            self.set_button(button, false);
        }
        PassThroughDecision::ForwardToSink
    }

    /// Record whether a mouse button event forwarded to the sink was suppressed (`true`) or
    /// passed through to the local OS (`false`).
    #[inline]
    pub(crate) fn record_button_outcome(&mut self, button: Button, down: bool, suppressed: bool) {
        if down {
            self.set_button(button, !suppressed);
        } else {
            self.set_button(button, false);
        }
    }
}

// ---------------------------------------------------------------------------
// Emergency bypass epoch state machine
// ---------------------------------------------------------------------------

/// Tracks local suppression bypass after the in-tap emergency hotkey fires.
///
/// If the engine is wedged and keeps returning `suppress = true` without calling `set_grab`,
/// bypass remains active so the user is never re-trapped. Once the engine acknowledges
/// `EmergencyRelease` (by calling `set_grab(false)`, advancing `grab_epoch`, or returning
/// `suppress = false` on a Local event), bypass resets cleanly so future crossings work normally.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct EmergencyBypass {
    bypass_epoch: Option<u64>,
}

impl EmergencyBypass {
    pub(crate) const fn new() -> Self {
        Self { bypass_epoch: None }
    }

    /// Arm emergency bypass at `current_epoch`.
    #[inline]
    pub(crate) fn trigger(&mut self, current_epoch: u64) {
        self.bypass_epoch = Some(current_epoch);
    }

    /// Returns `true` if bypass is currently active; clears bypass automatically if `grab_epoch`
    /// has advanced since [`Self::trigger`].
    #[inline]
    pub(crate) fn is_bypassed(&mut self, current_epoch: u64) -> bool {
        let Some(ep) = self.bypass_epoch else {
            return false;
        };
        if ep == current_epoch {
            true
        } else {
            self.bypass_epoch = None;
            false
        }
    }

    /// Combine a sink's `sink_suppress` return value with emergency bypass state, clearing bypass
    /// if the sink returned `false` (back in Local) or if `grab_epoch` advanced during the sink.
    #[inline]
    pub(crate) fn should_suppress(&mut self, sink_suppress: bool, current_epoch: u64) -> bool {
        if !sink_suppress {
            self.bypass_epoch = None;
            return false;
        }
        !self.is_bypassed(current_epoch)
    }
}

// ---------------------------------------------------------------------------
// Multi-monitor display geometry & step-and-clamp cursor logic
// ---------------------------------------------------------------------------

/// Active display geometry in global Quartz points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct DisplayRect {
    pub id: u32,
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub primary: bool,
}

impl DisplayRect {
    #[inline]
    pub(crate) fn left_i64(&self) -> i64 {
        self.x.round() as i64
    }

    #[inline]
    pub(crate) fn top_i64(&self) -> i64 {
        self.y.round() as i64
    }

    #[inline]
    pub(crate) fn width_i64(&self) -> i64 {
        self.w.round().max(0.0) as i64
    }

    #[inline]
    pub(crate) fn height_i64(&self) -> i64 {
        self.h.round().max(0.0) as i64
    }

    #[inline]
    pub(crate) fn right_i64(&self) -> i64 {
        self.left_i64() + self.width_i64()
    }

    #[inline]
    pub(crate) fn bottom_i64(&self) -> i64 {
        self.top_i64() + self.height_i64()
    }

    #[inline]
    pub(crate) fn width_f64(&self) -> f64 {
        self.width_i64() as f64
    }

    #[inline]
    pub(crate) fn height_f64(&self) -> f64 {
        self.height_i64() as f64
    }

    #[inline]
    pub(crate) fn max_local_x(&self) -> f64 {
        (self.width_f64() - 1.0).max(0.0)
    }

    #[inline]
    pub(crate) fn max_local_y(&self) -> f64 {
        (self.height_f64() - 1.0).max(0.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    #[inline]
    const fn to_blocked_edge(self) -> BlockedEdge {
        match self {
            Edge::Left => BlockedEdge::Left,
            Edge::Right => BlockedEdge::Right,
            Edge::Top => BlockedEdge::Top,
            Edge::Bottom => BlockedEdge::Bottom,
        }
    }
}

fn find_display_by_id(displays: &[DisplayRect], id: u32) -> Option<&DisplayRect> {
    displays
        .iter()
        .find(|d| d.id == id && d.width_i64() > 0 && d.height_i64() > 0)
}

fn find_primary_display(displays: &[DisplayRect]) -> Option<&DisplayRect> {
    displays
        .iter()
        .find(|d| d.primary && d.width_i64() > 0 && d.height_i64() > 0)
        .or_else(|| {
            displays
                .iter()
                .find(|d| d.width_i64() > 0 && d.height_i64() > 0)
        })
}

fn find_neighbor<'a>(
    displays: &'a [DisplayRect],
    src: &DisplayRect,
    dir: Edge,
    g_coord: f64,
) -> Option<(&'a DisplayRect, f64, f64)> {
    let src_left = src.left_i64();
    let src_right = src.right_i64();
    let src_top = src.top_i64();
    let src_bottom = src.bottom_i64();

    let mut best: Option<(bool, &'a DisplayRect, f64, f64)> = None;
    for dst in displays {
        if dst.id == src.id || dst.width_i64() <= 0 || dst.height_i64() <= 0 {
            continue;
        }
        let dst_left = dst.left_i64();
        let dst_right = dst.right_i64();
        let dst_top = dst.top_i64();
        let dst_bottom = dst.bottom_i64();

        let (touching, seg_min, seg_max) = match dir {
            Edge::Right => (
                dst_left == src_right,
                src_top.max(dst_top),
                src_bottom.min(dst_bottom),
            ),
            Edge::Left => (
                dst_right == src_left,
                src_top.max(dst_top),
                src_bottom.min(dst_bottom),
            ),
            Edge::Bottom => (
                dst_top == src_bottom,
                src_left.max(dst_left),
                src_right.min(dst_right),
            ),
            Edge::Top => (
                dst_bottom == src_top,
                src_left.max(dst_left),
                src_right.min(dst_right),
            ),
        };

        if !touching || seg_max <= seg_min {
            continue;
        }
        let seg_min = seg_min as f64;
        let seg_max = seg_max as f64;
        if g_coord < seg_min || g_coord > seg_max {
            continue;
        }
        let strict_inside = g_coord < seg_max;
        let is_better = match best {
            None => true,
            Some((best_strict, best_dst, _, _)) => {
                (strict_inside, Reverse(dst.id)) > (best_strict, Reverse(best_dst.id))
            }
        };
        if is_better {
            best = Some((strict_inside, dst, seg_min, seg_max));
        }
    }

    best.map(|(_, d, a, b)| (d, a, b))
}

/// Advance a logical cursor `(display_id, local_x, local_y)` by `(dx, dy)` using the exact same
/// step-and-clamp algorithm as `seam_core::VirtualCursor` and the Windows backend, returning the
/// final position plus any outer edge of this host's display union that blocked the move.
///
/// Non-shared monitor edges act as hard walls (clamping the blocked axis and sliding along the
/// free axis) rather than snapping across empty notches onto another display. Shared edges
/// between two displays of the same host transition smoothly and never report `blocked`.
pub(crate) fn step_logical_cursor_checked(
    displays: &[DisplayRect],
    mut display_id: u32,
    mut x: f64,
    mut y: f64,
    dx: f64,
    dy: f64,
) -> MoveOutcome {
    let mut rem_dx = if dx.is_finite() { dx } else { 0.0 };
    let mut rem_dy = if dy.is_finite() { dy } else { 0.0 };

    if !x.is_finite() {
        x = 0.0;
    }
    if !y.is_finite() {
        y = 0.0;
    }

    if find_display_by_id(displays, display_id).is_none() {
        if let Some(p) = find_primary_display(displays) {
            display_id = p.id;
            x = x.clamp(0.0, p.max_local_x());
            y = y.clamp(0.0, p.max_local_y());
        } else {
            return MoveOutcome {
                display_id,
                x: x + rem_dx,
                y: y + rem_dy,
                blocked: None,
            };
        }
    }

    let mut blocked: Option<BlockedEdge> = None;
    let max_iters = displays.len().max(1) + 4;
    for _ in 0..max_iters {
        let Some(cur) = find_display_by_id(displays, display_id) else {
            break;
        };
        let max_x = cur.max_local_x();
        let max_y = cur.max_local_y();
        let cur_w = cur.width_f64();
        let cur_h = cur.height_f64();

        let nx = x + rem_dx;
        let ny = y + rem_dy;

        let hit_left = rem_dx < 0.0 && nx < 0.0;
        let hit_right = rem_dx > 0.0 && nx > max_x;
        let hit_top = rem_dy < 0.0 && ny < 0.0;
        let hit_bottom = rem_dy > 0.0 && ny > max_y;

        if !hit_left && !hit_right && !hit_top && !hit_bottom {
            x = nx.clamp(0.0, max_x);
            y = ny.clamp(0.0, max_y);
            return MoveOutcome {
                display_id,
                x,
                y,
                blocked,
            };
        }

        let mut hits: [(f64, Edge); 2] = [(f64::INFINITY, Edge::Left); 2];
        let mut hit_count = 0usize;

        if hit_left {
            let t = (x / -rem_dx).clamp(0.0, 1.0);
            hits[hit_count] = (t, Edge::Left);
            hit_count += 1;
        } else if hit_right {
            let t = ((cur_w - x) / rem_dx).clamp(0.0, 1.0);
            hits[hit_count] = (t, Edge::Right);
            hit_count += 1;
        }

        if hit_top {
            let t = (y / -rem_dy).clamp(0.0, 1.0);
            hits[hit_count] = (t, Edge::Top);
            hit_count += 1;
        } else if hit_bottom {
            let t = ((cur_h - y) / rem_dy).clamp(0.0, 1.0);
            hits[hit_count] = (t, Edge::Bottom);
            hit_count += 1;
        }

        if hit_count == 2 && hits[1].0.total_cmp(&hits[0].0).is_lt() {
            hits.swap(0, 1);
        }
        let (t, dir) = hits[0];

        let cross_y = (y + t * rem_dy).clamp(0.0, cur_h);
        let cross_x = (x + t * rem_dx).clamp(0.0, cur_w);
        let g_coord = match dir {
            Edge::Left | Edge::Right => cur.top_i64() as f64 + cross_y,
            Edge::Top | Edge::Bottom => cur.left_i64() as f64 + cross_x,
        };

        if let Some((neighbor, seg_min, seg_max)) = find_neighbor(displays, cur, dir, g_coord) {
            let n_max_x = neighbor.max_local_x();
            let n_max_y = neighbor.max_local_y();
            let clamped_g = g_coord.clamp(seg_min, seg_max);

            // Crossing to a same-host display leaves any earlier wall behind so `blocked`
            // always refers to an edge the final `(display_id, x, y)` is actually touching.
            blocked = None;

            match dir {
                Edge::Right => {
                    let new_rem_dx = (x + rem_dx - cur_w).max(0.0);
                    let new_rem_dy = (1.0 - t) * rem_dy;
                    display_id = neighbor.id;
                    x = 0.0;
                    y = (clamped_g - neighbor.top_i64() as f64).clamp(0.0, n_max_y);
                    rem_dx = new_rem_dx;
                    rem_dy = new_rem_dy;
                }
                Edge::Left => {
                    let new_rem_dx = (x + rem_dx + 1.0).min(0.0);
                    let new_rem_dy = (1.0 - t) * rem_dy;
                    display_id = neighbor.id;
                    x = n_max_x;
                    y = (clamped_g - neighbor.top_i64() as f64).clamp(0.0, n_max_y);
                    rem_dx = new_rem_dx;
                    rem_dy = new_rem_dy;
                }
                Edge::Bottom => {
                    let new_rem_dx = (1.0 - t) * rem_dx;
                    let new_rem_dy = (y + rem_dy - cur_h).max(0.0);
                    display_id = neighbor.id;
                    x = (clamped_g - neighbor.left_i64() as f64).clamp(0.0, n_max_x);
                    y = 0.0;
                    rem_dx = new_rem_dx;
                    rem_dy = new_rem_dy;
                }
                Edge::Top => {
                    let new_rem_dx = (1.0 - t) * rem_dx;
                    let new_rem_dy = (y + rem_dy + 1.0).min(0.0);
                    display_id = neighbor.id;
                    x = (clamped_g - neighbor.left_i64() as f64).clamp(0.0, n_max_x);
                    y = n_max_y;
                    rem_dx = new_rem_dx;
                    rem_dy = new_rem_dy;
                }
            }
            continue;
        }

        // Hard wall on `dir` (outer edge of this host's display union): record the first wall
        // hit on this display, clamp the blocked axis, and slide along the free axis.
        if blocked.is_none() {
            blocked = Some(dir.to_blocked_edge());
        }
        match dir {
            Edge::Left => {
                x = 0.0;
                rem_dx = 0.0;
            }
            Edge::Right => {
                x = max_x;
                rem_dx = 0.0;
            }
            Edge::Top => {
                y = 0.0;
                rem_dy = 0.0;
            }
            Edge::Bottom => {
                y = max_y;
                rem_dy = 0.0;
            }
        }
    }

    MoveOutcome {
        display_id,
        x,
        y,
        blocked,
    }
}

/// Thin wrapper returning just `(display_id, local_x, local_y)` for callers/tests that don't need
/// the blocked outer edge.
#[cfg(test)]
pub(crate) fn step_logical_cursor(
    displays: &[DisplayRect],
    display_id: u32,
    x: f64,
    y: f64,
    dx: f64,
    dy: f64,
) -> (u32, f64, f64) {
    let out = step_logical_cursor_checked(displays, display_id, x, y, dx, dy);
    (out.display_id, out.x, out.y)
}

/// Compute the global Quartz center of the largest active display (for parking the cursor while
/// grabbed so it never sits near hot corners, Dock, Menu Bar, or display edges).
pub(crate) fn largest_display_center(displays: &[DisplayRect]) -> Option<(f64, f64)> {
    let best = displays
        .iter()
        .filter(|d| d.width_i64() > 0 && d.height_i64() > 0)
        .max_by(|a, b| {
            let area_a = a.width_i64().saturating_mul(a.height_i64());
            let area_b = b.width_i64().saturating_mul(b.height_i64());
            area_a
                .cmp(&area_b)
                .then_with(|| a.primary.cmp(&b.primary))
                .then_with(|| b.id.cmp(&a.id))
        })?;
    Some((
        best.x + (best.width_f64() * 0.5).floor(),
        best.y + (best.height_f64() * 0.5).floor(),
    ))
}

/// A measurement outside the active desktop cannot establish a displacement.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn on_display((x, y): (f64, f64), displays: &[DisplayRect]) -> bool {
    displays.iter().any(|d| {
        x >= d.x && x < d.x + d.width_f64() && y >= d.y && y < d.y + d.height_f64()
    })
}

/// Where to park the hidden cursor while grabbed: the centre of the display the cursor is on,
/// so that the park warp stays on that display and is as short as it can be, or of the largest
/// display when the cursor's display is unknown. A parked cursor is on its park display, so the
/// answer does not change while the grab lasts.
pub(crate) fn park_display_center(
    displays: &[DisplayRect],
    cursor: Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    let holds = |d: &&DisplayRect, slack: f64| {
        cursor.is_some_and(|(x, y)| {
            d.width_i64() > 0
                && d.height_i64() > 0
                && x >= d.x
                && y >= d.y
                && x < d.x + d.width_f64() + slack
                && y < d.y + d.height_f64() + slack
        })
    };
    // A cursor stopped by the far border of its display can read exactly one unit beyond it.
    let Some(on) = displays
        .iter()
        .find(|d| holds(d, 0.0))
        .or_else(|| displays.iter().find(|d| holds(d, 1.0)))
    else {
        return largest_display_center(displays);
    };
    Some((
        on.x + (on.width_f64() * 0.5).floor(),
        on.y + (on.height_f64() * 0.5).floor(),
    ))
}

/// How long (milliseconds) after an entry placement a cursor reading that still shows the place
/// from before it is not believed. The placement is a posted event: the system applies it a
/// moment later.
pub(crate) const PLACEMENT_SETTLE_MS: u64 = 30;

/// A cursor reading `read`, taken `since_ms` after the cursor was placed at `placed` from
/// `before` (global points), still shows where the cursor was before the placement. Reading it
/// as the truth would continue the remote motion from the park point instead of the entry
/// point.
#[inline]
pub(crate) fn reading_predates_placement(
    read: (f64, f64),
    before: (f64, f64),
    placed: (f64, f64),
    since_ms: u64,
) -> bool {
    let near = |a: (f64, f64), b: (f64, f64)| {
        (a.0 - b.0).abs() <= GRAB_PARK_DRIFT_TOLERANCE_PT && (a.1 - b.1).abs() <= GRAB_PARK_DRIFT_TOLERANCE_PT
    };
    since_ms <= PLACEMENT_SETTLE_MS && near(read, before) && !near(read, placed)
}

/// A pointer report says the hand moved by `(dx, dy)`, and the cursor is where the report
/// before it left it (`previous` and `at`, global points). For the focus trace: this is what
/// macOS does for the "local events suppression interval" after a cursor warp, when the mouse is
/// kept apart from the cursor. A cursor pressed against a screen border looks the same on the
/// axis of that border, so the reader has to look at the place too.
#[inline]
pub(crate) fn cursor_stood_still(previous: (f64, f64), at: (f64, f64), dx: f64, dy: f64) -> bool {
    const SAME_PLACE_PT: f64 = 0.01;
    (dx != 0.0 || dy != 0.0)
        && (at.0 - previous.0).abs() <= SAME_PLACE_PT
        && (at.1 - previous.1).abs() <= SAME_PLACE_PT
}

/// Returns `true` if a pointer position reported during grab has drifted away from the parked
/// center (indicating macOS broke cursor dissociation, e.g. after Mission Control or app switch).
#[inline]
pub(crate) fn cursor_drifted_from_park(
    loc_x: f64,
    loc_y: f64,
    park_x: f64,
    park_y: f64,
) -> bool {
    if !loc_x.is_finite() || !loc_y.is_finite() || !park_x.is_finite() || !park_y.is_finite() {
        return false;
    }
    (loc_x - park_x).abs() > GRAB_PARK_DRIFT_TOLERANCE_PT
        || (loc_y - park_y).abs() > GRAB_PARK_DRIFT_TOLERANCE_PT
}

// ---------------------------------------------------------------------------
// Long-lived grab cursor hide-counter rebalancing logic
// ---------------------------------------------------------------------------

/// Compute the next stacked `CGDisplayHideCursor` count for a watchdog tick when
/// `CGCursorIsVisible()` reports `true`, capping at [`MAX_WATCHDOG_HIDE_STACK`] so refcounts
/// stay bounded even if a future macOS stubs `CGCursorIsVisible()`.
#[inline]
pub(crate) const fn next_watchdog_hide_count(current: u32) -> Option<u32> {
    if current < MAX_WATCHDOG_HIDE_STACK {
        Some(current + 1)
    } else {
        None
    }
}

/// Number of `CGDisplayShowCursor` calls to issue when releasing a grab, always at least `1`.
#[inline]
pub(crate) const fn ungrab_show_count(hide_count: u32) -> u32 {
    if hide_count == 0 {
        1
    } else {
        hide_count
    }
}

/// Action produced by [`GrabHideCounter`] when re-asserting cursor hiding during long-lived grab.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrabHideAction {
    /// No hide/show calls needed.
    Noop,
    /// Call `CGDisplayShowCursor` `show_count` times, then `CGDisplayHideCursor` once if `hide`.
    Apply { show_count: u32, hide: bool },
}

/// Pure refcount state machine mirroring the lock-free hide-counter protocol in `macos/ffi.rs`
/// so unit tests verify balanced `CGDisplayHideCursor` / `CGDisplayShowCursor` transitions across
/// long-lived grabs, system event re-assertions, watchdog re-hides, and ungrab restoration.
#[cfg(test)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GrabHideCounter {
    grabbed: bool,
    hide_count: u32,
}

#[cfg(test)]
impl GrabHideCounter {
    pub(crate) const fn new() -> Self {
        Self {
            grabbed: false,
            hide_count: 0,
        }
    }

    pub(crate) const fn hide_count(&self) -> u32 {
        self.hide_count
    }

    pub(crate) fn on_grab_enter(&mut self) -> GrabHideAction {
        if self.grabbed {
            return GrabHideAction::Noop;
        }
        self.grabbed = true;
        self.hide_count = 1;
        GrabHideAction::Apply {
            show_count: 0,
            hide: true,
        }
    }

    /// Re-assert hiding after a rare system event (display reconfig, wake, unlock, tap timeout):
    /// drains the current process hide stack and re-hides once so refcount stays strictly `1`.
    pub(crate) fn on_system_reassert(&mut self) -> GrabHideAction {
        if !self.grabbed {
            return GrabHideAction::Noop;
        }
        let show_count = self.hide_count;
        self.hide_count = 1;
        GrabHideAction::Apply {
            show_count,
            hide: true,
        }
    }

    /// Watchdog saw `CGCursorIsVisible() == true` while grabbed: stack up to
    /// [`MAX_WATCHDOG_HIDE_STACK`] hides so another app's `ShowCursor` is immediately countered
    /// without flickering or unbounded refcount growth.
    pub(crate) fn on_watchdog_visible(&mut self) -> GrabHideAction {
        if !self.grabbed {
            return GrabHideAction::Noop;
        }
        let Some(next) = next_watchdog_hide_count(self.hide_count) else {
            return GrabHideAction::Noop;
        };
        self.hide_count = next;
        GrabHideAction::Apply {
            show_count: 0,
            hide: true,
        }
    }

    pub(crate) fn on_ungrab(&mut self) -> GrabHideAction {
        if !self.grabbed {
            return GrabHideAction::Noop;
        }
        self.grabbed = false;
        let show_count = ungrab_show_count(self.hide_count);
        self.hide_count = 0;
        GrabHideAction::Apply {
            show_count,
            hide: false,
        }
    }
}

/// Convert display-local logical coordinates `(display_id, local_x, local_y)` to global Quartz points.
pub(crate) fn display_local_to_global(
    displays: &[DisplayRect],
    display_id: u32,
    local_x: f64,
    local_y: f64,
) -> (f64, f64) {
    if let Some(d) = find_display_by_id(displays, display_id)
        .or_else(|| find_primary_display(displays))
    {
        let lx = if local_x.is_finite() {
            local_x.clamp(0.0, d.max_local_x())
        } else {
            0.0
        };
        let ly = if local_y.is_finite() {
            local_y.clamp(0.0, d.max_local_y())
        } else {
            0.0
        };
        (d.x + lx, d.y + ly)
    } else {
        (
            if local_x.is_finite() { local_x } else { 0.0 },
            if local_y.is_finite() { local_y } else { 0.0 },
        )
    }
}

/// Map a global Quartz point to `(display_id, local_x, local_y)`.
pub(crate) fn global_to_display_local(
    x: f64,
    y: f64,
    displays: &[DisplayRect],
    fallback_display_id: u32,
) -> (u32, f64, f64) {
    if displays.is_empty() {
        return (fallback_display_id, x, y);
    }

    // Prefer exact containment first.
    for d in displays {
        if d.w > 0.0 && d.h > 0.0 && x >= d.x && x < d.x + d.w && y >= d.y && y < d.y + d.h {
            return (
                d.id,
                (x - d.x).clamp(0.0, d.max_local_x()),
                (y - d.y).clamp(0.0, d.max_local_y()),
            );
        }
    }

    // Otherwise select the nearest display rectangle and clamp locally.
    let mut best = displays[0];
    let mut best_dist_sq = f64::INFINITY;
    for &d in displays {
        let max_x = d.x + d.max_local_x();
        let max_y = d.y + d.max_local_y();
        let cx = x.clamp(d.x, max_x);
        let cy = y.clamp(d.y, max_y);
        let dist_sq = (cx - x).powi(2) + (cy - y).powi(2);
        if dist_sq < best_dist_sq {
            best_dist_sq = dist_sq;
            best = d;
        }
    }

    let lx = (x - best.x).clamp(0.0, best.max_local_x());
    let ly = (y - best.y).clamp(0.0, best.max_local_y());
    (best.id, lx, ly)
}

// ---------------------------------------------------------------------------
// Receiver-side modifier flag composition & scroll accumulation
// ---------------------------------------------------------------------------

/// Returns `true` if `usage` is a modifier (`0xE0..=0xE7`) or CapsLock (`0x39`), which must not
/// emit synthetic `KeyDown(autorepeat=1)` events on macOS.
#[inline]
pub(crate) const fn is_modifier_or_capslock(usage: u16) -> bool {
    keymap::is_modifier(usage) || usage == hid::KEY_CAPS_LOCK
}

/// Tracks currently held remote modifiers (`0xE0..=0xE7`) and CapsLock latch state for injected
/// Quartz events.
pub(crate) struct ModifierState {
    held_mask: u8,
    caps_lock_on: bool,
}

impl ModifierState {
    pub(crate) fn new(caps_lock_on: bool) -> Self {
        Self {
            held_mask: 0,
            caps_lock_on,
        }
    }

    /// Synchronize the CapsLock latch state from live `CGEventSourceFlagsState(HIDSystemState)`.
    #[inline]
    pub(crate) fn set_caps_lock(&mut self, caps_lock_on: bool) {
        self.caps_lock_on = caps_lock_on;
    }

    /// Update state for a modifier HID usage (`0xE0..=0xE7`) or `KEY_CAPS_LOCK`.
    /// Returns `true` if `usage` is a modifier / CapsLock key (and should emit `FlagsChanged`).
    pub(crate) fn update(&mut self, usage: u16, down: bool) -> bool {
        if usage == hid::KEY_CAPS_LOCK {
            if down {
                self.caps_lock_on = !self.caps_lock_on;
            }
            return true;
        }
        let bit = match usage {
            hid::KEY_LEFT_CONTROL => MOD_BIT_LCTRL,
            hid::KEY_LEFT_SHIFT => MOD_BIT_LSHIFT,
            hid::KEY_LEFT_ALT => MOD_BIT_LALT,
            hid::KEY_LEFT_GUI => MOD_BIT_LGUI,
            hid::KEY_RIGHT_CONTROL => MOD_BIT_RCTRL,
            hid::KEY_RIGHT_SHIFT => MOD_BIT_RSHIFT,
            hid::KEY_RIGHT_ALT => MOD_BIT_RALT,
            hid::KEY_RIGHT_GUI => MOD_BIT_RGUI,
            _ => return false,
        };
        if down {
            self.held_mask |= bit;
        } else {
            self.held_mask &= !bit;
        }
        true
    }

    /// Compose the raw `CGEventFlags` bitfield for an injected event.
    pub(crate) fn cg_flags_bits(&self, extra_numeric_pad: bool) -> u64 {
        let mut bits = 0u64;
        if (self.held_mask & MOD_BIT_LCTRL) != 0 {
            bits |= CG_FLAG_MASK_CONTROL | NX_DEVICELCTLKEYMASK;
        }
        if (self.held_mask & MOD_BIT_RCTRL) != 0 {
            bits |= CG_FLAG_MASK_CONTROL | NX_DEVICERCTLKEYMASK;
        }
        if (self.held_mask & MOD_BIT_LSHIFT) != 0 {
            bits |= CG_FLAG_MASK_SHIFT | NX_DEVICELSHIFTKEYMASK;
        }
        if (self.held_mask & MOD_BIT_RSHIFT) != 0 {
            bits |= CG_FLAG_MASK_SHIFT | NX_DEVICERSHIFTKEYMASK;
        }
        if (self.held_mask & MOD_BIT_LALT) != 0 {
            bits |= CG_FLAG_MASK_ALTERNATE | NX_DEVICELALTKEYMASK;
        }
        if (self.held_mask & MOD_BIT_RALT) != 0 {
            bits |= CG_FLAG_MASK_ALTERNATE | NX_DEVICERALTKEYMASK;
        }
        if (self.held_mask & MOD_BIT_LGUI) != 0 {
            bits |= CG_FLAG_MASK_COMMAND | NX_DEVICELCMDKEYMASK;
        }
        if (self.held_mask & MOD_BIT_RGUI) != 0 {
            bits |= CG_FLAG_MASK_COMMAND | NX_DEVICERCMDKEYMASK;
        }
        if self.caps_lock_on {
            bits |= CG_FLAG_MASK_ALPHA_SHIFT;
        }
        if extra_numeric_pad {
            bits |= CG_FLAG_MASK_NUMERIC_PAD;
        }
        bits
    }
}

// ---------------------------------------------------------------------------
// macOS scroll capture decoding & injection planning (Mouse vs Trackpad)
// ---------------------------------------------------------------------------

/// Decode CoreGraphics `kCGScrollWheelEventScrollPhase` (field 99) into [`ScrollPhase`].
#[inline]
pub(crate) const fn decode_cg_scroll_phase(raw: i64) -> ScrollPhase {
    match raw {
        CG_SCROLL_PHASE_MAY_BEGIN => ScrollPhase::MayBegin,
        CG_SCROLL_PHASE_BEGAN => ScrollPhase::Began,
        CG_SCROLL_PHASE_CHANGED => ScrollPhase::Changed,
        CG_SCROLL_PHASE_ENDED => ScrollPhase::Ended,
        CG_SCROLL_PHASE_CANCELLED => ScrollPhase::Cancelled,
        _ => ScrollPhase::None,
    }
}

/// Decode CoreGraphics `kCGScrollWheelEventMomentumPhase` (field 123) into [`MomentumPhase`].
#[inline]
pub(crate) const fn decode_cg_momentum_phase(raw: i64) -> MomentumPhase {
    match raw {
        CG_MOMENTUM_PHASE_BEGIN => MomentumPhase::Began,
        CG_MOMENTUM_PHASE_CONTINUE => MomentumPhase::Changed,
        CG_MOMENTUM_PHASE_END => MomentumPhase::Ended,
        _ => MomentumPhase::None,
    }
}

/// Encode [`ScrollPhase`] into CoreGraphics `kCGScrollWheelEventScrollPhase` (field 99).
#[inline]
pub(crate) const fn encode_cg_scroll_phase(phase: ScrollPhase) -> i64 {
    match phase {
        ScrollPhase::None => CG_SCROLL_PHASE_NONE,
        ScrollPhase::MayBegin => CG_SCROLL_PHASE_MAY_BEGIN,
        ScrollPhase::Began => CG_SCROLL_PHASE_BEGAN,
        ScrollPhase::Changed => CG_SCROLL_PHASE_CHANGED,
        ScrollPhase::Ended => CG_SCROLL_PHASE_ENDED,
        ScrollPhase::Cancelled => CG_SCROLL_PHASE_CANCELLED,
    }
}

/// Encode [`MomentumPhase`] into CoreGraphics `kCGScrollWheelEventMomentumPhase` (field 123).
#[inline]
pub(crate) const fn encode_cg_momentum_phase(momentum: MomentumPhase) -> i64 {
    match momentum {
        MomentumPhase::None => CG_MOMENTUM_PHASE_NONE,
        MomentumPhase::Began => CG_MOMENTUM_PHASE_BEGIN,
        MomentumPhase::Changed => CG_MOMENTUM_PHASE_CONTINUE,
        MomentumPhase::Ended => CG_MOMENTUM_PHASE_END,
    }
}

#[inline]
fn clean_f32(v: f64) -> f32 {
    if !v.is_finite() || v == 0.0 {
        0.0
    } else {
        v as f32
    }
}

/// Decode a captured macOS `kCGEventScrollWheel` event into Seam's canonical [`ScrollEvent`].
///
/// Classification rules (per v0.2 spec):
/// - Non-continuous (`!is_continuous`): physical notched mouse wheel -> `PointerDevice::Mouse`,
///   `precise = false`, `phase = None`, `momentum = None`, deltas = `DeltaAxis * 120.0`.
/// - Continuous with phases (`phase != None || momentum != None`): `PointerDevice::Trackpad`,
///   `precise = true`, point deltas (`PointDeltaAxis1/2`) and exact phases preserved.
/// - Continuous without phases (e.g. Magic Mouse surface / free-spin wheel without phases):
///   `PointerDevice::Mouse`, `precise = true`, point deltas (`PointDeltaAxis1/2`).
///
/// Sign convention: `+dy` = scroll up (`+Axis1`), `+dx` = scroll right (`-Axis2`).
pub(crate) fn decode_mac_scroll(
    is_continuous: bool,
    scroll_phase_raw: i64,
    momentum_phase_raw: i64,
    point_axis1: f64,
    point_axis2: f64,
    line_axis1: i64,
    line_axis2: i64,
) -> ScrollEvent {
    if !is_continuous {
        let dx = -(line_axis2 as f64) * NOTCHES_PER_LINE;
        let dy = (line_axis1 as f64) * NOTCHES_PER_LINE;
        return ScrollEvent {
            dx: clean_f32(dx),
            dy: clean_f32(dy),
            precise: false,
            device: PointerDevice::Mouse,
            phase: ScrollPhase::None,
            momentum: MomentumPhase::None,
        };
    }

    let phase = decode_cg_scroll_phase(scroll_phase_raw);
    let momentum = decode_cg_momentum_phase(momentum_phase_raw);
    let has_phases = phase != ScrollPhase::None || momentum != MomentumPhase::None;

    ScrollEvent {
        dx: clean_f32(-point_axis2),
        dy: clean_f32(point_axis1),
        precise: true,
        device: if has_phases {
            PointerDevice::Trackpad
        } else {
            PointerDevice::Mouse
        },
        phase,
        momentum,
    }
}

/// One CoreGraphics scroll event to post on macOS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MacScrollOp {
    /// Discrete physical mouse wheel event:
    /// `CGScrollEventUnit::Line`, `IsContinuous = 0`, NO scroll/momentum phase fields set.
    MouseLines { wheel1: i32, wheel2: i32 },
    /// Continuous trackpad event:
    /// `CGScrollEventUnit::Pixel`, `IsContinuous = 1`, explicit `ScrollPhase` & `MomentumPhase`.
    TrackpadPixels {
        wheel1: i32,
        wheel2: i32,
        scroll_phase: ScrollPhase,
        momentum_phase: MomentumPhase,
    },
}

/// Result of planning an incoming [`ScrollEvent`] for macOS CoreGraphics injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacScrollPlan {
    pub ops: [Option<MacScrollOp>; 2],
    pub len: usize,
    /// If `Some(deadline)`, schedule an idle check at `deadline` to synthesize `ScrollPhase::Ended`.
    pub idle_end_deadline: Option<Instant>,
}

impl MacScrollPlan {
    fn new(idle_end_deadline: Option<Instant>) -> Self {
        Self {
            ops: [None, None],
            len: 0,
            idle_end_deadline,
        }
    }

    fn push(&mut self, op: MacScrollOp) {
        if self.len < self.ops.len() {
            self.ops[self.len] = Some(op);
            self.len += 1;
        }
    }

    #[cfg(test)]
    pub(crate) fn as_vec(&self) -> Vec<MacScrollOp> {
        self.ops[..self.len].iter().flatten().copied().collect()
    }
}

/// Fractional axis accumulator used by [`MacScrollInjector`] for both mouse lines and trackpad
/// pixels, resetting stale remainders after idle pauses or direction reversals.
struct AxisAccumulator {
    rem_x: f64,
    rem_y: f64,
    last_scale: f64,
    last_time: Option<Instant>,
    /// See [`crate::Inject::keep_remainders`].
    keep: bool,
}

impl AxisAccumulator {
    fn new() -> Self {
        Self {
            keep: false,
            rem_x: 0.0,
            rem_y: 0.0,
            last_scale: 0.0,
            last_time: None,
        }
    }

    fn clear(&mut self) {
        self.rem_x = 0.0;
        self.rem_y = 0.0;
    }

    /// Convert Seam `(dx, dy)` into macOS `(wheel1_y, wheel2_x)` integer steps, dividing by `scale`
    /// (`120.0` for mouse notches, `10.0` for continuous mouse pixels -> lines, `1.0` for trackpad
    /// pixels).
    fn step(&mut self, dx: f64, dy: f64, scale: f64, now: Instant) -> (i32, i32) {
        let stale = self
            .last_time
            .is_some_and(|t| !self.keep && now.duration_since(t) > SCROLL_REMAINDER_IDLE);
        if stale || (self.last_scale - scale).abs() > f64::EPSILON {
            self.clear();
        }
        self.last_scale = scale;
        self.last_time = Some(now);

        // macOS Axis1: + = up (matches Seam +dy).
        // macOS Axis2: + = left (negated from Seam +dx = right).
        let unit_x = if dx.is_finite() { -dx / scale } else { 0.0 };
        let unit_y = if dy.is_finite() { dy / scale } else { 0.0 };

        // Clear residual remainder on direction reversal so tiny fractions never fight a reversal.
        if unit_x != 0.0 && self.rem_x != 0.0 && unit_x.signum() != self.rem_x.signum() {
            self.rem_x = 0.0;
        }
        if unit_y != 0.0 && self.rem_y != 0.0 && unit_y.signum() != self.rem_y.signum() {
            self.rem_y = 0.0;
        }

        let total_x = unit_x + self.rem_x;
        let total_y = unit_y + self.rem_y;

        let step_x = whole_steps(total_x, self.keep);
        let step_y = whole_steps(total_y, self.keep);

        self.rem_x = total_x - step_x;
        self.rem_y = total_y - step_y;

        let wheel2 = step_x.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        let wheel1 = step_y.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
        (wheel1, wheel2)
    }
}

/// Stateful planner for macOS scroll injection supporting both physical mouse wheels and
/// trackpad gestures (with `Began`/`Ended` synthesis and 80 ms idle expiration when the source
/// only emits `Changed` or `None`).
pub(crate) struct MacScrollInjector {
    mouse_accum: AxisAccumulator,
    trackpad_accum: AxisAccumulator,
    gesture_open: bool,
    may_begin_open: bool,
    synthesized_gesture: bool,
    idle_deadline: Option<Instant>,
}

impl MacScrollInjector {
    pub(crate) fn new() -> Self {
        Self {
            mouse_accum: AxisAccumulator::new(),
            trackpad_accum: AxisAccumulator::new(),
            gesture_open: false,
            may_begin_open: false,
            synthesized_gesture: false,
            idle_deadline: None,
        }
    }

    /// See [`crate::Inject::keep_remainders`].
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn set_keep(&mut self, keep: bool) {
        self.mouse_accum.clear();
        self.mouse_accum.keep = keep;
        self.trackpad_accum.keep = keep;
    }

    /// Current idle deadline for a synthesized trackpad gesture, if any.
    #[inline]
    pub(crate) fn idle_deadline(&self) -> Option<Instant> {
        self.idle_deadline
    }

    fn close_open_gesture(&mut self, plan: &mut MacScrollPlan) {
        if self.gesture_open {
            plan.push(MacScrollOp::TrackpadPixels {
                wheel1: 0,
                wheel2: 0,
                scroll_phase: ScrollPhase::Ended,
                momentum_phase: MomentumPhase::None,
            });
            self.gesture_open = false;
            self.synthesized_gesture = false;
            self.may_begin_open = false;
            self.idle_deadline = None;
            self.trackpad_accum.clear();
        }
    }

    /// Plan CoreGraphics scroll operation(s) for an incoming [`ScrollEvent`].
    pub(crate) fn process(&mut self, ev: ScrollEvent, now: Instant) -> MacScrollPlan {
        let is_trackpad = match ev.device {
            PointerDevice::Trackpad => true,
            PointerDevice::Mouse => false,
            PointerDevice::Unknown => ev.precise,
        };

        let mut plan = MacScrollPlan::new(None);
        let dx = f64::from(ev.dx);
        let dy = f64::from(ev.dy);

        if !is_trackpad {
            // Close any open trackpad gesture cleanly before posting a physical mouse wheel event.
            self.close_open_gesture(&mut plan);

            let scale = if ev.precise {
                MOUSE_PRECISE_PIXELS_PER_LINE
            } else {
                NOTCHES_PER_LINE
            };
            let (wheel1, wheel2) = self.mouse_accum.step(dx, dy, scale, now);
            if wheel1 != 0 || wheel2 != 0 {
                plan.push(MacScrollOp::MouseLines { wheel1, wheel2 });
            }
            plan.idle_end_deadline = None;
            return plan;
        }

        // Trackpad event: clear stale mouse remainders.
        self.mouse_accum.clear();

        // If an earlier synthesized gesture has already expired before the timer ran, close it
        // cleanly before starting the new event.
        if self.synthesized_gesture && self.idle_deadline.is_some_and(|d| now >= d) {
            self.close_open_gesture(&mut plan);
        }

        // 1. Inertial momentum phase (fingers already lifted -> ScrollPhase is always None).
        if ev.momentum != MomentumPhase::None {
            self.close_open_gesture(&mut plan);
            let (wheel1, wheel2) = self.trackpad_accum.step(dx, dy, 1.0, now);
            if ev.momentum == MomentumPhase::Ended {
                self.trackpad_accum.clear();
            }
            if ev.momentum != MomentumPhase::Changed || wheel1 != 0 || wheel2 != 0 {
                plan.push(MacScrollOp::TrackpadPixels {
                    wheel1,
                    wheel2,
                    scroll_phase: ScrollPhase::None,
                    momentum_phase: ev.momentum,
                });
            }
            plan.idle_end_deadline = self.idle_deadline;
            return plan;
        }

        // 2. Finger gesture phases.
        match ev.phase {
            ScrollPhase::MayBegin => {
                self.trackpad_accum.clear();
                self.may_begin_open = true;
                plan.push(MacScrollOp::TrackpadPixels {
                    wheel1: 0,
                    wheel2: 0,
                    scroll_phase: ScrollPhase::MayBegin,
                    momentum_phase: MomentumPhase::None,
                });
            }
            ScrollPhase::Began => {
                if self.gesture_open {
                    self.close_open_gesture(&mut plan);
                }
                self.trackpad_accum.clear();
                let (wheel1, wheel2) = self.trackpad_accum.step(dx, dy, 1.0, now);
                self.gesture_open = true;
                self.synthesized_gesture = false;
                self.may_begin_open = false;
                self.idle_deadline = None;
                plan.push(MacScrollOp::TrackpadPixels {
                    wheel1,
                    wheel2,
                    scroll_phase: ScrollPhase::Began,
                    momentum_phase: MomentumPhase::None,
                });
            }
            ScrollPhase::Ended => {
                if self.gesture_open {
                    let (wheel1, wheel2) = self.trackpad_accum.step(dx, dy, 1.0, now);
                    self.trackpad_accum.clear();
                    self.gesture_open = false;
                    self.synthesized_gesture = false;
                    self.may_begin_open = false;
                    self.idle_deadline = None;
                    plan.push(MacScrollOp::TrackpadPixels {
                        wheel1,
                        wheel2,
                        scroll_phase: ScrollPhase::Ended,
                        momentum_phase: MomentumPhase::None,
                    });
                }
            }
            ScrollPhase::Cancelled => {
                if self.gesture_open || self.may_begin_open {
                    self.trackpad_accum.clear();
                    self.gesture_open = false;
                    self.synthesized_gesture = false;
                    self.may_begin_open = false;
                    self.idle_deadline = None;
                    plan.push(MacScrollOp::TrackpadPixels {
                        wheel1: 0,
                        wheel2: 0,
                        scroll_phase: ScrollPhase::Cancelled,
                        momentum_phase: MomentumPhase::None,
                    });
                }
            }
            ScrollPhase::Changed | ScrollPhase::None => {
                let has_nonzero_input =
                    (dx.is_finite() && dx != 0.0) || (dy.is_finite() && dy != 0.0);
                if !self.gesture_open {
                    if !has_nonzero_input {
                        plan.idle_end_deadline = None;
                        return plan;
                    }
                    // Source omitted `Began`: synthesize `Began` and arm the 80 ms idle timer.
                    self.trackpad_accum.clear();
                    let (wheel1, wheel2) = self.trackpad_accum.step(dx, dy, 1.0, now);
                    self.gesture_open = true;
                    self.synthesized_gesture = true;
                    self.may_begin_open = false;
                    self.idle_deadline = Some(now + TRACKPAD_SYNTH_IDLE);
                    plan.push(MacScrollOp::TrackpadPixels {
                        wheel1,
                        wheel2,
                        scroll_phase: ScrollPhase::Began,
                        momentum_phase: MomentumPhase::None,
                    });
                } else {
                    let (wheel1, wheel2) = self.trackpad_accum.step(dx, dy, 1.0, now);
                    if self.synthesized_gesture {
                        self.idle_deadline = Some(now + TRACKPAD_SYNTH_IDLE);
                    }
                    if wheel1 != 0 || wheel2 != 0 {
                        plan.push(MacScrollOp::TrackpadPixels {
                            wheel1,
                            wheel2,
                            scroll_phase: ScrollPhase::Changed,
                            momentum_phase: MomentumPhase::None,
                        });
                    }
                }
            }
        }

        plan.idle_end_deadline = self.idle_deadline;
        plan
    }

    /// Check whether a synthesized trackpad gesture has been idle for >= 80 ms and, if so, emit
    /// its synthetic `ScrollPhase::Ended` event.
    pub(crate) fn poll_idle(&mut self, now: Instant) -> Option<MacScrollOp> {
        if self.gesture_open && self.synthesized_gesture {
            if let Some(deadline) = self.idle_deadline {
                if now >= deadline {
                    self.gesture_open = false;
                    self.synthesized_gesture = false;
                    self.may_begin_open = false;
                    self.idle_deadline = None;
                    self.trackpad_accum.clear();
                    return Some(MacScrollOp::TrackpadPixels {
                        wheel1: 0,
                        wheel2: 0,
                        scroll_phase: ScrollPhase::Ended,
                        momentum_phase: MomentumPhase::None,
                    });
                }
            }
        }
        None
    }
}

#[cfg(test)]
pub(crate) struct ScrollAccumulator {
    inner: MacScrollInjector,
}

#[cfg(test)]
impl ScrollAccumulator {
    pub(crate) fn new() -> Self {
        Self {
            inner: MacScrollInjector::new(),
        }
    }

    /// Accumulate fractional scroll units and return whole `(wheel1_y, wheel2_x)` i32 steps.
    pub(crate) fn step(&mut self, dx: f64, dy: f64, precise: bool, now: Instant) -> (i32, i32) {
        let ev = ScrollEvent {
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
        };
        let plan = self.inner.process(ev, now);
        for op in plan.as_vec() {
            match op {
                MacScrollOp::MouseLines { wheel1, wheel2 } => return (wheel1, wheel2),
                MacScrollOp::TrackpadPixels {
                    wheel1,
                    wheel2,
                    scroll_phase: ScrollPhase::Began | ScrollPhase::Changed,
                    ..
                } => return (wheel1, wheel2),
                _ => {}
            }
        }
        (0, 0)
    }
}

/// Normalize desired logical (Quartz point) display positions for macOS
/// `CGConfigureDisplayOrigin`, anchoring the primary display at `(0, 0)` and validating that
/// every requested `display_id` is currently active.
#[allow(dead_code)]
pub(crate) fn normalize_macos_origins(
    current: &[DisplayInfo],
    desired: &[DisplayPosition],
) -> anyhow::Result<Vec<(u32, i32, i32)>> {
    if current.len() != desired.len() {
        anyhow::bail!("active macOS displays changed before Apply");
    }
    if current.is_empty() {
        return Ok(Vec::new());
    }
    let mut desired_map = std::collections::HashMap::with_capacity(desired.len());
    for pos in desired {
        if !current.iter().any(|d| d.id == pos.display_id) {
            anyhow::bail!("unknown macOS display id {}", pos.display_id);
        }
        if desired_map.insert(pos.display_id, (pos.local_x, pos.local_y)).is_some() {
            anyhow::bail!("duplicate macOS display id {}", pos.display_id);
        }
    }

    let primary = current.iter().find(|d| d.primary).unwrap_or(&current[0]);
    let (p_x, p_y) = desired_map
        .get(&primary.id)
        .copied()
        .unwrap_or((primary.local_x, primary.local_y));

    let mut out = Vec::with_capacity(current.len());
    for d in current {
        let (x, y) = desired_map
            .get(&d.id)
            .copied()
            .unwrap_or((d.local_x, d.local_y));
        out.push((d.id, x.saturating_sub(p_x), y.saturating_sub(p_y)));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::warp::GrabbedMove;

    #[test]
    fn a_cursor_reading_from_before_an_entry_placement_is_not_believed() {
        let (park, entry) = ((720.0, 450.0), (2.0, 300.0));
        // A local move right after the placement: the system still reports the park point.
        assert!(reading_predates_placement(park, park, entry, 1));
        assert!(reading_predates_placement((723.0, 448.0), park, entry, PLACEMENT_SETTLE_MS));
        // The placement took effect, or the hand has moved the cursor since: believed.
        assert!(!reading_predates_placement((40.0, 310.0), park, entry, 1));
        assert!(!reading_predates_placement((600.0, 450.0), park, entry, 1));
        // Later the park point is a place like any other.
        assert!(!reading_predates_placement(park, park, entry, PLACEMENT_SETTLE_MS + 1));
        // Placed where it already was: nothing to tell apart.
        assert!(!reading_predates_placement(park, park, (724.0, 452.0), 1));
    }

    #[test]
    fn a_report_that_leaves_the_cursor_in_place_is_told_from_one_that_moves_it() {
        let entry = (0.0, 300.0);
        // The hand moves and every report is located at the entry point.
        assert!(cursor_stood_still(entry, entry, 24.0, -3.0));
        assert!(cursor_stood_still(entry, (0.004, 300.0), 0.0, 1.0));
        // The cursor followed the hand, by a whole report or by part of a point.
        assert!(!cursor_stood_still(entry, (24.0, 297.0), 24.0, -3.0));
        assert!(!cursor_stood_still(entry, (0.3, 300.0), 1.0, 0.0));
        // A report without motion says nothing.
        assert!(!cursor_stood_still(entry, entry, 0.0, 0.0));
    }

    // -----------------------------------------------------------------------
    // LocalPassThroughTracker bitset & grab transition tests (Finding 1)
    // -----------------------------------------------------------------------

    #[test]
    fn passthrough_bitset_covers_all_256_usages_and_ignores_out_of_range() {
        let mut tracker = LocalPassThroughTracker::new();
        let probe_usages = [
            0x00u16,
            hid::KEY_A,
            0x3F,
            0x40,
            0x7F,
            0x80,
            0xBF,
            0xC0,
            hid::KEY_LEFT_CONTROL,
            hid::KEY_LEFT_SHIFT,
            hid::KEY_RIGHT_GUI,
            0xFF,
        ];

        for &u in &probe_usages {
            assert!(!tracker.is_key_held(u));
            tracker.set_key(u, true);
            assert!(tracker.is_key_held(u), "expected usage 0x{u:02X} held");
        }

        // Setting/checking usage >= 256 must be a safe no-op.
        tracker.set_key(256, true);
        tracker.set_key(u16::MAX, true);
        assert!(!tracker.is_key_held(256));
        assert!(!tracker.is_key_held(u16::MAX));

        // Clearing one usage does not disturb neighbors across word boundaries.
        tracker.set_key(0x3F, false);
        assert!(!tracker.is_key_held(0x3F));
        assert!(tracker.is_key_held(0x40));
        assert!(tracker.is_key_held(hid::KEY_LEFT_SHIFT));

        // Taking a key while grabbed clears it exactly once.
        assert_eq!(
            tracker.decide_key(hid::KEY_LEFT_SHIFT, false, false, true),
            PassThroughDecision::PassThroughReleaseLocally
        );
        assert!(!tracker.is_key_held(hid::KEY_LEFT_SHIFT));
        assert_eq!(
            tracker.decide_key(hid::KEY_LEFT_SHIFT, false, false, true),
            PassThroughDecision::ForwardToSink
        );
    }

    #[test]
    fn held_shift_and_key_across_crossing_release_locally_without_forwarding() {
        let mut tracker = LocalPassThroughTracker::new();

        // 1. Local mode: user holds Left Shift and 'A' (passed through to macOS).
        assert_eq!(
            tracker.decide_key(hid::KEY_LEFT_SHIFT, true, false, false),
            PassThroughDecision::ForwardToSink
        );
        tracker.record_key_outcome(hid::KEY_LEFT_SHIFT, true, false);
        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, false, false),
            PassThroughDecision::ForwardToSink
        );
        tracker.record_key_outcome(hid::KEY_A, true, false);
        assert!(tracker.is_key_held(hid::KEY_LEFT_SHIFT));
        assert!(tracker.is_key_held(hid::KEY_A));

        // 2. Cursor crosses to remote (now grabbed = true).
        // Hardware auto-repeat of 'A' while grabbed must NOT forward to remote (would stick on remote).
        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, true, true),
            PassThroughDecision::SuppressLocalAutoRepeat
        );
        assert!(tracker.is_key_held(hid::KEY_A));

        // 3. Releasing 'A' and Left Shift while grabbed passes them through to macOS locally and
        //    does NOT forward them to the sink.
        assert_eq!(
            tracker.decide_key(hid::KEY_A, false, false, true),
            PassThroughDecision::PassThroughReleaseLocally
        );
        assert_eq!(
            tracker.decide_key(hid::KEY_LEFT_SHIFT, false, false, true),
            PassThroughDecision::PassThroughReleaseLocally
        );
        assert!(!tracker.is_key_held(hid::KEY_A));
        assert!(!tracker.is_key_held(hid::KEY_LEFT_SHIFT));

        // 4. Subsequent press + auto-repeat + release of 'A' and Left Shift while grabbed
        //    forward normally to the sink and are suppressed locally.
        assert_eq!(
            tracker.decide_key(hid::KEY_LEFT_SHIFT, true, false, true),
            PassThroughDecision::ForwardToSink
        );
        tracker.record_key_outcome(hid::KEY_LEFT_SHIFT, true, true);
        assert!(!tracker.is_key_held(hid::KEY_LEFT_SHIFT));

        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, false, true),
            PassThroughDecision::ForwardToSink
        );
        tracker.record_key_outcome(hid::KEY_A, true, true);
        // Auto-repeat of a key pressed while grabbed DOES forward to sink.
        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, true, true),
            PassThroughDecision::ForwardToSink
        );
        tracker.record_key_outcome(hid::KEY_A, true, true);

        assert_eq!(
            tracker.decide_key(hid::KEY_A, false, false, true),
            PassThroughDecision::ForwardToSink
        );
        assert_eq!(
            tracker.decide_key(hid::KEY_LEFT_SHIFT, false, false, true),
            PassThroughDecision::ForwardToSink
        );
    }

    #[test]
    fn drag_button_across_crossing_releases_locally_and_subsequent_remote_clicks_forward() {
        let mut tracker = LocalPassThroughTracker::new();

        for btn in [
            Button::Left,
            Button::Right,
            Button::Middle,
            Button::Back,
            Button::Forward,
        ] {
            // Press in Local mode -> passed through locally.
            assert_eq!(
                tracker.decide_button(btn, true, false),
                PassThroughDecision::ForwardToSink
            );
            tracker.record_button_outcome(btn, true, false);
            assert!(tracker.is_button_held(btn));

            // Release after crossing to Remote -> passes through locally, NOT forwarded to sink.
            assert_eq!(
                tracker.decide_button(btn, false, true),
                PassThroughDecision::PassThroughReleaseLocally
            );
            assert!(!tracker.is_button_held(btn));

            // Next click while grabbed -> forwarded to sink & suppressed locally.
            assert_eq!(
                tracker.decide_button(btn, true, true),
                PassThroughDecision::ForwardToSink
            );
            tracker.record_button_outcome(btn, true, true);
            assert!(!tracker.is_button_held(btn));

            assert_eq!(
                tracker.decide_button(btn, false, true),
                PassThroughDecision::ForwardToSink
            );
            tracker.record_button_outcome(btn, false, true);
        }
    }

    #[test]
    fn key_held_before_crossing_and_released_after_returning_local_clears_cleanly() {
        let mut tracker = LocalPassThroughTracker::new();
        tracker.seed_modifiers(MOD_BIT_LSHIFT);
        assert!(tracker.is_key_held(hid::KEY_LEFT_SHIFT));

        // Cross to remote, then return to local without releasing Shift.
        // Release in Local mode -> ForwardToSink (which returns suppress=false) and clears bitset.
        assert_eq!(
            tracker.decide_key(hid::KEY_LEFT_SHIFT, false, false, false),
            PassThroughDecision::ForwardToSink
        );
        assert!(!tracker.is_key_held(hid::KEY_LEFT_SHIFT));
    }

    // -----------------------------------------------------------------------
    // Multi-monitor step-and-clamp cursor tests (Finding 2)
    // -----------------------------------------------------------------------

    fn two_different_height_displays() -> Vec<DisplayRect> {
        vec![
            DisplayRect {
                id: 1,
                x: 0.0,
                y: 0.0,
                w: 1920.0,
                h: 1080.0,
                primary: true,
            },
            DisplayRect {
                id: 2,
                x: 1920.0,
                y: 200.0,
                w: 1440.0,
                h: 900.0,
                primary: false,
            },
        ]
    }

    #[test]
    fn step_cursor_slides_along_non_shared_edge_on_different_height_displays() {
        let displays = two_different_height_displays();

        // Display 1: [0..1920, 0..1080]
        // Display 2: [1920..3360, 200..1100]
        // Shared vertical seam is y in [200, 1080]; empty notches exist at:
        // - top-right of Display 1: x >= 1920, y in [0, 200)
        // - bottom-left of Display 2: x < 1920, y in (1080, 1100]

        // 1. Push hard into the empty notch above Display 2 from Display 1 (1915, 50).
        // Old nearest-display clamping snapped (2115, 60) onto Display 2 (2115, 200)!
        // Step-and-clamp treats the non-shared right edge as a wall and slides down to (1919, 60).
        let (id, x, y) = step_logical_cursor(&displays, 1, 1915.0, 50.0, 200.0, 10.0);
        assert_eq!((id, x, y), (1, 1919.0, 60.0));
        assert_eq!(display_local_to_global(&displays, id, x, y), (1919.0, 60.0));

        // 2. Push left from Display 2's lower overhang (y_local = 890 -> global y = 1090 > 1080).
        // Must clamp on Display 2's left wall (0, 890) rather than jumping onto Display 1!
        let (id, x, y) = step_logical_cursor(&displays, 2, 5.0, 890.0, -100.0, 0.0);
        assert_eq!((id, x, y), (2, 0.0, 890.0));
        assert_eq!(
            display_local_to_global(&displays, id, x, y),
            (1920.0, 1090.0)
        );

        // 3. Cross smoothly across the shared seam y = 500 (Display 2 local y = 300) and back.
        let (id, x, y) = step_logical_cursor(&displays, 1, 1915.0, 500.0, 10.0, 0.0);
        assert_eq!((id, x, y), (2, 5.0, 300.0));
        let (id, x, y) = step_logical_cursor(&displays, id, x, y, -10.0, 0.0);
        assert_eq!((id, x, y), (1, 1915.0, 500.0));

        // 4. Move diagonally from Display 2 (50, 5) into the top wall above Display 2 and left:
        // Hits Display 2 top wall first (t = 5/20 = 0.25 vs left t = 50/100 = 0.5), clamps y = 0,
        // slides left across shared boundary y_global = 200 onto Display 1 (1870, 200).
        let (id, x, y) = step_logical_cursor(&displays, 2, 50.0, 5.0, -100.0, -20.0);
        assert_eq!((id, x, y), (1, 1870.0, 200.0));
    }

    #[test]
    fn step_cursor_vertical_different_width_displays_slide_along_non_shared_edge() {
        // Wide external monitor stacked above narrower MacBook built-in display:
        // Top display 10: [0..2560, -1440..0]
        // Bottom display 11: [500..2012, 0..982] (1512x982)
        let displays = vec![
            DisplayRect {
                id: 10,
                x: 0.0,
                y: -1440.0,
                w: 2560.0,
                h: 1440.0,
                primary: false,
            },
            DisplayRect {
                id: 11,
                x: 500.0,
                y: 0.0,
                w: 1512.0,
                h: 982.0,
                primary: true,
            },
        ];

        // Pushing down at x = 100 (left of bottom display's x = 500) hits bottom wall and slides
        // horizontally without snapping onto display 11.
        let (id, x, y) = step_logical_cursor(&displays, 10, 100.0, 1435.0, 20.0, 100.0);
        assert_eq!((id, x, y), (10, 120.0, 1439.0));

        // Pushing down across shared segment x = 1000 transitions cleanly onto display 11 (500, 5)
        // and pushing back up returns symmetrically.
        let (id, x, y) = step_logical_cursor(&displays, 10, 1000.0, 1435.0, 0.0, 10.0);
        assert_eq!((id, x, y), (11, 500.0, 5.0));
        let (id, x, y) = step_logical_cursor(&displays, id, x, y, 0.0, -10.0);
        assert_eq!((id, x, y), (10, 1000.0, 1435.0));
    }

    #[test]
    fn step_cursor_handles_non_finite_deltas_and_removed_display() {
        let displays = two_different_height_displays();

        // Non-finite deltas produce no movement.
        assert_eq!(
            step_logical_cursor(&displays, 1, 100.0, 200.0, f64::NAN, f64::INFINITY),
            (1, 100.0, 200.0)
        );

        // Unknown display ID falls back to primary and clamps.
        let (id, x, y) = step_logical_cursor(&displays, 999, 5000.0, 5000.0, -10.0, -20.0);
        assert_eq!((id, x, y), (1, 1909.0, 1059.0));

        // Global <-> display-local conversion round-trips inside secondary display.
        assert_eq!(
            global_to_display_local(2500.0, 500.0, &displays, 1),
            (2, 580.0, 300.0)
        );
    }

    // -----------------------------------------------------------------------
    // FlagsDecoder & emergency hotkey tests (Finding 4)
    // -----------------------------------------------------------------------

    #[test]
    fn flags_decoder_distinguishes_left_and_right_shift_held_simultaneously() {
        let mut dec = FlagsDecoder::new(0);

        // Press Left Shift (0x38)
        let f1 = CG_FLAG_MASK_SHIFT | NX_DEVICELSHIFTKEYMASK;
        let (evs, n) = dec.decode(0x38, f1);
        assert_eq!(n, 1);
        assert_eq!(
            evs[0],
            Some(CapturedEvent::Key {
                usage: hid::KEY_LEFT_SHIFT,
                down: true,
            })
        );

        // Press Right Shift (0x3C) while Left Shift stays held
        let f2 = CG_FLAG_MASK_SHIFT | NX_DEVICELSHIFTKEYMASK | NX_DEVICERSHIFTKEYMASK;
        let (evs, n) = dec.decode(0x3C, f2);
        assert_eq!(n, 1);
        assert_eq!(
            evs[0],
            Some(CapturedEvent::Key {
                usage: hid::KEY_RIGHT_SHIFT,
                down: true,
            })
        );

        // Release Left Shift while Right Shift stays held (MaskShift remains 1!)
        let f3 = CG_FLAG_MASK_SHIFT | NX_DEVICERSHIFTKEYMASK;
        let (evs, n) = dec.decode(0x38, f3);
        assert_eq!(n, 1);
        assert_eq!(
            evs[0],
            Some(CapturedEvent::Key {
                usage: hid::KEY_LEFT_SHIFT,
                down: false,
            })
        );

        // Release Right Shift
        let (evs, n) = dec.decode(0x3C, 0);
        assert_eq!(n, 1);
        assert_eq!(
            evs[0],
            Some(CapturedEvent::Key {
                usage: hid::KEY_RIGHT_SHIFT,
                down: false,
            })
        );
    }

    #[test]
    fn flags_decoder_falls_back_to_generic_mask_without_device_bits() {
        let mut dec = FlagsDecoder::new(0);
        let (evs, n) = dec.decode(0x37, CG_FLAG_MASK_COMMAND);
        assert_eq!(n, 1);
        assert_eq!(
            evs[0],
            Some(CapturedEvent::Key {
                usage: hid::KEY_LEFT_GUI,
                down: true,
            })
        );

        let (evs, n) = dec.decode(0x37, 0);
        assert_eq!(n, 1);
        assert_eq!(
            evs[0],
            Some(CapturedEvent::Key {
                usage: hid::KEY_LEFT_GUI,
                down: false,
            })
        );
    }

    #[test]
    fn flags_decoder_emits_capslock_tap_on_toggle_only() {
        let mut dec = FlagsDecoder::new(0);

        // Toggle ON -> emits down + up
        let (evs, n) = dec.decode(KVK_CAPS_LOCK, CG_FLAG_MASK_ALPHA_SHIFT);
        assert_eq!(n, 2);
        assert_eq!(
            evs[0],
            Some(CapturedEvent::Key {
                usage: hid::KEY_CAPS_LOCK,
                down: true,
            })
        );
        assert_eq!(
            evs[1],
            Some(CapturedEvent::Key {
                usage: hid::KEY_CAPS_LOCK,
                down: false,
            })
        );

        // Redundant release event while still latched -> ignored
        let (_, n) = dec.decode(KVK_CAPS_LOCK, CG_FLAG_MASK_ALPHA_SHIFT);
        assert_eq!(n, 0);

        // Toggle OFF -> emits down + up
        let (_, n) = dec.decode(KVK_CAPS_LOCK, 0);
        assert_eq!(n, 2);
    }

    #[test]
    fn emergency_hotkey_detects_modifiers_pressed_before_and_after_crossing() {
        // Ctrl held already in Local mode (before crossing)
        let mut dec = FlagsDecoder::new(CG_FLAG_MASK_CONTROL | NX_DEVICELCTLKEYMASK);
        assert!(!dec.is_emergency_hotkey(KVK_ESCAPE, 0));

        // Option pressed in Local mode
        dec.decode(
            0x3A,
            CG_FLAG_MASK_CONTROL
                | NX_DEVICELCTLKEYMASK
                | CG_FLAG_MASK_ALTERNATE
                | NX_DEVICELALTKEYMASK,
        );
        assert!(!dec.is_emergency_hotkey(KVK_ESCAPE, 0));

        // Shift pressed after crossing (grabbed); even if macOS drops suppressed flags on Esc KeyDown
        // (event_flags_bits == 0), the decoder still detects the full Ctrl+Opt+Shift chord!
        dec.decode(
            0x3C,
            CG_FLAG_MASK_CONTROL
                | NX_DEVICELCTLKEYMASK
                | CG_FLAG_MASK_ALTERNATE
                | NX_DEVICELALTKEYMASK
                | CG_FLAG_MASK_SHIFT
                | NX_DEVICERSHIFTKEYMASK,
        );
        assert!(dec.is_emergency_hotkey(KVK_ESCAPE, 0));
        // Non-Escape keys must never trigger the emergency hotkey.
        assert!(!dec.is_emergency_hotkey(0x00, 0));

        // Releasing Right Shift disarms the chord.
        dec.decode(
            0x3C,
            CG_FLAG_MASK_CONTROL
                | NX_DEVICELCTLKEYMASK
                | CG_FLAG_MASK_ALTERNATE
                | NX_DEVICELALTKEYMASK,
        );
        assert!(!dec.is_emergency_hotkey(KVK_ESCAPE, 0));

        // Resyncing after tap timeout clears stale modifiers.
        dec.resync_from_flags(0);
        assert_eq!(dec.held_mask(), 0);
        assert!(!dec.is_emergency_hotkey(KVK_ESCAPE, 0));
    }

    #[test]
    fn emergency_bypass_protects_against_wedged_sink_and_resets_for_future_crossings() {
        let mut bypass = EmergencyBypass::new();

        // Healthy engine: emergency triggers at epoch 1, sink calls set_grab(false) -> epoch 2.
        bypass.trigger(1);
        assert!(bypass.is_bypassed(1));
        assert!(!bypass.is_bypassed(2)); // cleared once epoch advances
        assert!(bypass.should_suppress(true, 3)); // later crossing works!

        // Wedged sink / mac_probe: epoch stays 5 and sink keeps returning true -> stays bypassed.
        bypass.trigger(5);
        assert!(!bypass.should_suppress(true, 5));
        assert!(bypass.is_bypassed(5));

        // As soon as sink returns false (back in Local), bypass clears even without epoch change.
        assert!(!bypass.should_suppress(false, 5));
        assert!(!bypass.is_bypassed(5));
        // Later crossing suppresses normally.
        assert!(bypass.should_suppress(true, 6));
    }

    // -----------------------------------------------------------------------
    // Inject ModifierState, CapsLock sync, and ScrollAccumulator tests (Findings 5 & 6)
    // -----------------------------------------------------------------------

    #[test]
    fn modifier_state_tracks_left_right_and_live_capslock_sync() {
        let mut mods = ModifierState::new(false);
        assert!(is_modifier_or_capslock(hid::KEY_LEFT_GUI));
        assert!(is_modifier_or_capslock(hid::KEY_CAPS_LOCK));
        assert!(!is_modifier_or_capslock(hid::KEY_E));

        assert!(mods.update(hid::KEY_LEFT_GUI, true));
        assert!(mods.update(hid::KEY_RIGHT_SHIFT, true));
        let f = mods.cg_flags_bits(false);
        assert_ne!(f & CG_FLAG_MASK_COMMAND, 0);
        assert_ne!(f & CG_FLAG_MASK_SHIFT, 0);
        assert_ne!(f & NX_DEVICELCMDKEYMASK, 0);
        assert_ne!(f & NX_DEVICERSHIFTKEYMASK, 0);
        assert_eq!(f & NX_DEVICELSHIFTKEYMASK, 0);

        // Local CapsLock toggled ON on Mac -> set_caps_lock(true) updates composed flags immediately.
        mods.set_caps_lock(true);
        assert_ne!(mods.cg_flags_bits(false) & CG_FLAG_MASK_ALPHA_SHIFT, 0);
        // Local CapsLock toggled OFF -> cleared immediately without touching held modifiers.
        mods.set_caps_lock(false);
        assert_eq!(mods.cg_flags_bits(false) & CG_FLAG_MASK_ALPHA_SHIFT, 0);
        assert_ne!(mods.cg_flags_bits(false) & CG_FLAG_MASK_COMMAND, 0);

        // Remote CapsLock press toggles on down only.
        assert!(mods.update(hid::KEY_CAPS_LOCK, true));
        assert_ne!(mods.cg_flags_bits(false) & CG_FLAG_MASK_ALPHA_SHIFT, 0);
        assert!(mods.update(hid::KEY_CAPS_LOCK, false));
        assert_ne!(mods.cg_flags_bits(false) & CG_FLAG_MASK_ALPHA_SHIFT, 0);
        assert!(mods.update(hid::KEY_CAPS_LOCK, true));
        assert_eq!(mods.cg_flags_bits(false) & CG_FLAG_MASK_ALPHA_SHIFT, 0);
    }

    #[test]
    fn scroll_accumulator_handles_fractional_notches_and_sign_inversion() {
        let mut acc = ScrollAccumulator::new();
        let t0 = Instant::now();

        // Two half-notches vertical up (+60 each) -> 0 then +1 line
        assert_eq!(acc.step(0.0, 60.0, false, t0), (0, 0));
        assert_eq!(acc.step(0.0, 60.0, false, t0), (1, 0));

        // Horizontal right (+120) -> macOS wheel2 = -1
        assert_eq!(acc.step(120.0, 0.0, false, t0), (0, -1));

        // Switch to precise mode clears remainder and passes pixel units directly
        assert_eq!(acc.step(5.5, -10.5, true, t0), (-10, -5));
        assert_eq!(acc.step(0.5, -0.5, true, t0), (-1, -1));
    }

    // -----------------------------------------------------------------------
    // v0.2 tests: scroll capture classification, Mouse/Trackpad injection,
    // phase synthesis + 80 ms idle end, move_rel_checked outer-edge blocking,
    // long-lived grab parking/drift/hide-counter, Fn key exclusion
    // -----------------------------------------------------------------------

    #[test]
    fn decode_mac_scroll_classifies_mouse_notches_trackpad_and_continuous_mouse() {
        // 1. Non-continuous mouse wheel -> Mouse, precise=false, notches * 120, no phases.
        let mouse = decode_mac_scroll(false, 0, 0, 0.0, 0.0, 2, -1);
        assert_eq!(
            mouse,
            ScrollEvent {
                dx: 120.0, // macOS Axis2 = -1 (right) -> Seam +120
                dy: 240.0, // macOS Axis1 = +2 (up) -> Seam +240
                precise: false,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            }
        );

        // 2. Continuous with ScrollPhase::Began -> Trackpad, precise=true, point deltas.
        let tp_began = decode_mac_scroll(true, CG_SCROLL_PHASE_BEGAN, 0, -12.5, 4.0, 0, 0);
        assert_eq!(
            tp_began,
            ScrollEvent {
                dx: -4.0,
                dy: -12.5,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Began,
                momentum: MomentumPhase::None,
            }
        );

        // 3. Continuous with zero delta and ScrollPhase::Ended -> still Trackpad Ended.
        let tp_ended = decode_mac_scroll(true, CG_SCROLL_PHASE_ENDED, 0, 0.0, 0.0, 0, 0);
        assert_eq!(
            tp_ended,
            ScrollEvent {
                dx: 0.0,
                dy: 0.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Ended,
                momentum: MomentumPhase::None,
            }
        );

        // 4. Continuous with MomentumPhase::Continue (ScrollPhase = 0) -> Trackpad momentum.
        let tp_mom = decode_mac_scroll(true, 0, CG_MOMENTUM_PHASE_CONTINUE, 7.0, -3.0, 0, 0);
        assert_eq!(
            tp_mom,
            ScrollEvent {
                dx: 3.0,
                dy: 7.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::Changed,
            }
        );

        // 5. Continuous WITHOUT any phases (Magic Mouse / free-spin wheel) -> Mouse precise.
        let magic_mouse = decode_mac_scroll(true, 0, 0, 15.0, -5.0, 0, 0);
        assert_eq!(
            magic_mouse,
            ScrollEvent {
                dx: 5.0,
                dy: 15.0,
                precise: true,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            }
        );
    }

    #[test]
    fn scroll_phase_and_momentum_codecs_roundtrip() {
        for phase in [
            ScrollPhase::None,
            ScrollPhase::MayBegin,
            ScrollPhase::Began,
            ScrollPhase::Changed,
            ScrollPhase::Ended,
            ScrollPhase::Cancelled,
        ] {
            assert_eq!(decode_cg_scroll_phase(encode_cg_scroll_phase(phase)), phase);
        }

        for mom in [
            MomentumPhase::None,
            MomentumPhase::Began,
            MomentumPhase::Changed,
            MomentumPhase::Ended,
        ] {
            assert_eq!(
                decode_cg_momentum_phase(encode_cg_momentum_phase(mom)),
                mom
            );
        }
    }

    /// Input from another computer scrolled at a quarter of its speed: one notch every half
    /// second is a quarter of a line each, and the pause must not eat it.
    #[test]
    fn slowed_scrolling_adds_up_across_pauses_when_remainders_are_kept() {
        let notch = |dy: f32| ScrollEvent { dy, device: PointerDevice::Mouse, ..ScrollEvent::default() };
        let lines = |inj: &mut MacScrollInjector, dy: f32, count: u64| {
            let t0 = Instant::now();
            (0..count)
                .flat_map(|i| inj.process(notch(dy), t0 + Duration::from_millis(500 * i)).as_vec())
                .map(|op| match op {
                    MacScrollOp::MouseLines { wheel1, .. } => i64::from(wheel1),
                    other => panic!("a wheel stays a wheel: {other:?}"),
                })
                .sum::<i64>()
        };
        let mut plain = MacScrollInjector::new();
        assert_eq!(lines(&mut plain, 30.0, 40), 0, "without it every pause eats the fraction");
        for percent in (5..=60).map(|k| k * 5) {
            let mut kept = MacScrollInjector::new();
            kept.set_keep(true);
            let step = 120.0 * percent as f32 / 100.0;
            assert_eq!(lines(&mut kept, -step, 100), -i64::from(percent), "{percent} %");
            // Turning round drops what is left, so the first step back is not eaten.
            assert_eq!(lines(&mut kept, step, 100), i64::from(percent), "{percent} % back");
        }
    }

    #[test]
    fn mac_scroll_injector_emits_physical_mouse_lines_with_fraction_accumulation() {
        let mut inj = MacScrollInjector::new();
        let t0 = Instant::now();

        // Standard Windows mouse notch (-120 vertical = 1 line down)
        let plan = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: -120.0,
                precise: false,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            },
            t0,
        );
        assert_eq!(
            plan.as_vec(),
            vec![MacScrollOp::MouseLines {
                wheel1: -1,
                wheel2: 0
            }]
        );
        assert_eq!(plan.idle_end_deadline, None);

        // High-res mouse fractional detents: +40 + +40 + +40 -> 0, 0, +1 line
        for expected in [vec![], vec![], vec![MacScrollOp::MouseLines { wheel1: 1, wheel2: 0 }]] {
            let p = inj.process(
                ScrollEvent {
                    dx: 0.0,
                    dy: 40.0,
                    precise: false,
                    device: PointerDevice::Mouse,
                    phase: ScrollPhase::None,
                    momentum: MomentumPhase::None,
                },
                t0,
            );
            assert_eq!(p.as_vec(), expected);
        }

        // Direction reversal clears stale remainder immediately
        let _ = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: 90.0, // +0.75 lines stored
                precise: false,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            },
            t0,
        );
        let rev = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: -120.0, // reversal clears +0.75 and emits -1 immediately
                precise: false,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            },
            t0,
        );
        assert_eq!(
            rev.as_vec(),
            vec![MacScrollOp::MouseLines {
                wheel1: -1,
                wheel2: 0
            }]
        );

        // Continuous mouse (Magic Mouse / free-spin) still emits MouseLines (10 px = 1 line)
        let cont_mouse = inj.process(
            ScrollEvent {
                dx: 20.0, // right -> wheel2 = -2
                dy: -10.0, // down -> wheel1 = -1
                precise: true,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            },
            t0,
        );
        assert_eq!(
            cont_mouse.as_vec(),
            vec![MacScrollOp::MouseLines {
                wheel1: -1,
                wheel2: -2
            }]
        );
    }

    #[test]
    fn mac_scroll_injector_preserves_native_trackpad_phases_and_momentum() {
        let mut inj = MacScrollInjector::new();
        let t0 = Instant::now();

        let p0 = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: 0.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::MayBegin,
                momentum: MomentumPhase::None,
            },
            t0,
        );
        assert_eq!(
            p0.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: 0,
                wheel2: 0,
                scroll_phase: ScrollPhase::MayBegin,
                momentum_phase: MomentumPhase::None,
            }]
        );
        assert_eq!(p0.idle_end_deadline, None);

        let p1 = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: -5.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Began,
                momentum: MomentumPhase::None,
            },
            t0 + Duration::from_millis(5),
        );
        assert_eq!(
            p1.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: -5,
                wheel2: 0,
                scroll_phase: ScrollPhase::Began,
                momentum_phase: MomentumPhase::None,
            }]
        );
        // Real Began does NOT arm synthesized 80 ms idle end (user can hold fingers still!).
        assert_eq!(p1.idle_end_deadline, None);

        let p2 = inj.process(
            ScrollEvent {
                dx: 3.0,
                dy: -8.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Changed,
                momentum: MomentumPhase::None,
            },
            t0 + Duration::from_millis(200),
        );
        assert_eq!(
            p2.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: -8,
                wheel2: -3,
                scroll_phase: ScrollPhase::Changed,
                momentum_phase: MomentumPhase::None,
            }]
        );
        assert_eq!(p2.idle_end_deadline, None);

        let p3 = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: 0.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Ended,
                momentum: MomentumPhase::None,
            },
            t0 + Duration::from_millis(220),
        );
        assert_eq!(
            p3.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: 0,
                wheel2: 0,
                scroll_phase: ScrollPhase::Ended,
                momentum_phase: MomentumPhase::None,
            }]
        );

        // Inertial momentum sequence after fingers lift
        let m1 = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: -6.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::Began,
            },
            t0 + Duration::from_millis(225),
        );
        assert_eq!(
            m1.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: -6,
                wheel2: 0,
                scroll_phase: ScrollPhase::None,
                momentum_phase: MomentumPhase::Began,
            }]
        );
        let m2 = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: 0.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::Ended,
            },
            t0 + Duration::from_millis(400),
        );
        assert_eq!(
            m2.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: 0,
                wheel2: 0,
                scroll_phase: ScrollPhase::None,
                momentum_phase: MomentumPhase::Ended,
            }]
        );
    }

    #[test]
    fn mac_scroll_injector_synthesizes_began_and_idle_ended_after_80ms() {
        let mut inj = MacScrollInjector::new();
        let t0 = Instant::now();

        // Source sends only Changed (no Began) -> first event synthesizes Began and arms 80 ms timer.
        let p1 = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: -4.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Changed,
                momentum: MomentumPhase::None,
            },
            t0,
        );
        assert_eq!(
            p1.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: -4,
                wheel2: 0,
                scroll_phase: ScrollPhase::Began,
                momentum_phase: MomentumPhase::None,
            }]
        );
        assert_eq!(p1.idle_end_deadline, Some(t0 + TRACKPAD_SYNTH_IDLE));

        // Second event at +30 ms -> Changed, deadline pushed to t0 + 110 ms.
        let p2 = inj.process(
            ScrollEvent {
                dx: 2.0,
                dy: -6.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::Changed,
                momentum: MomentumPhase::None,
            },
            t0 + Duration::from_millis(30),
        );
        assert_eq!(
            p2.as_vec(),
            vec![MacScrollOp::TrackpadPixels {
                wheel1: -6,
                wheel2: -2,
                scroll_phase: ScrollPhase::Changed,
                momentum_phase: MomentumPhase::None,
            }]
        );
        assert_eq!(
            p2.idle_end_deadline,
            Some(t0 + Duration::from_millis(30) + TRACKPAD_SYNTH_IDLE)
        );

        // Before 80 ms idle (at +109 ms) -> no Ended yet.
        assert_eq!(inj.poll_idle(t0 + Duration::from_millis(109)), None);

        // At +110 ms (80 ms idle) -> synthetic Ended emitted!
        assert_eq!(
            inj.poll_idle(t0 + Duration::from_millis(110)),
            Some(MacScrollOp::TrackpadPixels {
                wheel1: 0,
                wheel2: 0,
                scroll_phase: ScrollPhase::Ended,
                momentum_phase: MomentumPhase::None,
            })
        );
        assert_eq!(inj.idle_deadline(), None);
        // Second poll is a no-op.
        assert_eq!(inj.poll_idle(t0 + Duration::from_millis(200)), None);
    }

    #[test]
    fn mac_scroll_injector_flushes_open_trackpad_gesture_before_mouse_scroll() {
        let mut inj = MacScrollInjector::new();
        let t0 = Instant::now();

        let _ = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: -5.0,
                precise: true,
                device: PointerDevice::Trackpad,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            },
            t0,
        );

        // Mouse wheel arrives before 80 ms -> flushes Trackpad Ended, then posts MouseLines.
        let plan = inj.process(
            ScrollEvent {
                dx: 0.0,
                dy: 120.0,
                precise: false,
                device: PointerDevice::Mouse,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            },
            t0 + Duration::from_millis(10),
        );
        assert_eq!(
            plan.as_vec(),
            vec![
                MacScrollOp::TrackpadPixels {
                    wheel1: 0,
                    wheel2: 0,
                    scroll_phase: ScrollPhase::Ended,
                    momentum_phase: MomentumPhase::None,
                },
                MacScrollOp::MouseLines {
                    wheel1: 1,
                    wheel2: 0,
                },
            ]
        );
        assert_eq!(plan.idle_end_deadline, None);
    }

    #[test]
    fn step_logical_cursor_checked_reports_outer_edges_and_never_shared_seams() {
        let displays = two_different_height_displays();

        // Interior move: not blocked.
        assert_eq!(
            step_logical_cursor_checked(&displays, 1, 500.0, 500.0, 25.0, -15.0),
            MoveOutcome {
                display_id: 1,
                x: 525.0,
                y: 485.0,
                blocked: None,
            }
        );

        // Cross shared seam between Display 1 and Display 2: NOT blocked.
        assert_eq!(
            step_logical_cursor_checked(&displays, 1, 1915.0, 500.0, 10.0, 0.0),
            MoveOutcome {
                display_id: 2,
                x: 5.0,
                y: 300.0,
                blocked: None,
            }
        );

        // Push into non-shared right outer edge (empty notch above Display 2): blocked Right.
        assert_eq!(
            step_logical_cursor_checked(&displays, 1, 1915.0, 50.0, 200.0, 10.0),
            MoveOutcome {
                display_id: 1,
                x: 1919.0,
                y: 60.0,
                blocked: Some(BlockedEdge::Right),
            }
        );

        // Push left from Display 2's lower overhang (non-shared left outer edge): blocked Left.
        assert_eq!(
            step_logical_cursor_checked(&displays, 2, 5.0, 890.0, -100.0, 0.0),
            MoveOutcome {
                display_id: 2,
                x: 0.0,
                y: 890.0,
                blocked: Some(BlockedEdge::Left),
            }
        );

        // Huge flick across shared seam hitting Display 2's outer right edge: blocked Right on D2.
        assert_eq!(
            step_logical_cursor_checked(&displays, 1, 1915.0, 500.0, 2000.0, 0.0),
            MoveOutcome {
                display_id: 2,
                x: 1439.0,
                y: 300.0,
                blocked: Some(BlockedEdge::Right),
            }
        );

        // Already sitting at outer top edge moving up -> blocked Top; moving parallel -> None.
        assert_eq!(
            step_logical_cursor_checked(&displays, 1, 500.0, 0.0, 0.0, -1.0),
            MoveOutcome {
                display_id: 1,
                x: 500.0,
                y: 0.0,
                blocked: Some(BlockedEdge::Top),
            }
        );
        assert_eq!(
            step_logical_cursor_checked(&displays, 1, 500.0, 0.0, 10.0, 0.0),
            MoveOutcome {
                display_id: 1,
                x: 510.0,
                y: 0.0,
                blocked: None,
            }
        );

        // Bottom outer edge blocked.
        assert_eq!(
            step_logical_cursor_checked(&displays, 1, 500.0, 1075.0, 0.0, 20.0),
            MoveOutcome {
                display_id: 1,
                x: 500.0,
                y: 1079.0,
                blocked: Some(BlockedEdge::Bottom),
            }
        );

        // Diagonal slide hitting Display 2 top wall then crossing onto Display 1 interior:
        // final position is interior on Display 1 -> blocked is None.
        assert_eq!(
            step_logical_cursor_checked(&displays, 2, 50.0, 5.0, -100.0, -20.0),
            MoveOutcome {
                display_id: 1,
                x: 1870.0,
                y: 200.0,
                blocked: None,
            }
        );
    }

    #[test]
    fn return_jump_requires_an_actual_point_on_the_desktop() {
        let displays = two_different_height_displays();
        for d in &displays {
            assert!(on_display((d.x, d.y), &displays));
            assert!(on_display((d.x + d.max_local_x(), d.y + d.max_local_y()), &displays));
        }
        for p in [(f64::NAN, 0.), (0., f64::INFINITY), (99999., 0.), (0., -99999.)] {
            assert!(!on_display(p, &displays));
        }
        assert!(!on_display((0., 0.), &[]));
    }

    #[test]
    fn largest_display_center_and_drift_detection() {
        let displays = two_different_height_displays();
        // Display 1 (1920x1080) is larger than Display 2 (1440x900).
        assert_eq!(largest_display_center(&displays), Some((960.0, 540.0)));
        assert_eq!(largest_display_center(&[]), None);

        // The park point is on the display the cursor is leaving, not on the largest one.
        let small = displays.iter().find(|d| d.id == 2).unwrap();
        let on_small = (small.x + small.width_f64() - 1.0, small.y + 10.0);
        assert_eq!(
            park_display_center(&displays, Some(on_small)),
            Some((small.x + 720.0, small.y + 450.0))
        );
        // Parked there, the answer stays the same.
        let parked = park_display_center(&displays, Some(on_small));
        assert_eq!(park_display_center(&displays, parked), parked);
        // Unknown or off every display: the largest one, as before.
        assert_eq!(park_display_center(&displays, None), Some((960.0, 540.0)));
        assert_eq!(park_display_center(&displays, Some((-9_000.0, 0.0))), Some((960.0, 540.0)));

        // Drift tolerance is 8.0 pt (avoids Retina rounding / display clamping false positives).
        assert!(!cursor_drifted_from_park(960.0, 540.0, 960.0, 540.0));
        assert!(!cursor_drifted_from_park(968.0, 532.0, 960.0, 540.0));
        assert!(cursor_drifted_from_park(968.1, 540.0, 960.0, 540.0));
        assert!(cursor_drifted_from_park(960.0, 531.5, 960.0, 540.0));
        assert!(!cursor_drifted_from_park(f64::NAN, 540.0, 960.0, 540.0));
    }

    #[test]
    fn synthetic_warp_move_and_stray_autorepeat_are_filtered_while_grabbed() {
        // 1. Zero-delta move while grabbed is always filtered.
        let mut warp = crate::warp::ParkWarpFilter::new();
        assert_eq!(warp.on_grabbed_move((720.0, 450.0), 0.0, 0.0, 10), GrabbedMove::Drop);
        // 2. CGWarp from left edge (0, 450) to center (720, 450) producing MouseMoved(dx=+720, dy=0)
        //    at park center is detected and dropped!
        warp.begin_grab();
        warp.note_warp(Some((0.0, 450.0)), (720.0, 450.0), 100);
        assert_eq!(warp.on_grabbed_move((720.0, 450.0), 720.0, 0.0, 108), GrabbedMove::Drop);
        // 3. Real physical mouse move (dx=+12, dy=-4) right after warp is NOT dropped.
        assert_eq!(
            warp.on_grabbed_move((720.0, 450.0), 12.0, -4.0, 116),
            GrabbedMove::Hand { dx: 12.0, dy: -4.0 }
        );
        //    Nor is the hand's part of the event that carries the warp (a fast crossing).
        warp.note_warp(Some((0.0, 450.0)), (720.0, 450.0), 200);
        assert_eq!(
            warp.on_grabbed_move((720.0, 450.0), 720.0 - 90.0, 6.0, 208),
            GrabbedMove::Corrected { dx: -90.0, dy: 6.0 }
        );

        // 4. Stray OS autorepeat for a key never freshly pressed while grabbed is suppressed.
        let mut tracker = LocalPassThroughTracker::new();
        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, true, true),
            PassThroughDecision::SuppressLocalAutoRepeat
        );
        // Fresh non-repeat press while grabbed IS forwarded, and subsequent repeats ARE forwarded.
        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, false, true),
            PassThroughDecision::ForwardToSink
        );
        tracker.record_key_outcome(hid::KEY_A, true, true);
        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, true, true),
            PassThroughDecision::ForwardToSink
        );
        // After release, stray repeat is suppressed again.
        assert_eq!(
            tracker.decide_key(hid::KEY_A, false, false, true),
            PassThroughDecision::ForwardToSink
        );
        tracker.record_key_outcome(hid::KEY_A, false, true);
        assert_eq!(
            tracker.decide_key(hid::KEY_A, true, true, true),
            PassThroughDecision::SuppressLocalAutoRepeat
        );
    }

    #[test]
    fn grab_hide_counter_balances_reasserts_and_caps_watchdog_stack() {
        let mut c = GrabHideCounter::new();
        assert_eq!(c.on_ungrab(), GrabHideAction::Noop);
        assert_eq!(c.on_system_reassert(), GrabHideAction::Noop);

        // Enter grab -> 1 hide.
        assert_eq!(
            c.on_grab_enter(),
            GrabHideAction::Apply {
                show_count: 0,
                hide: true
            }
        );
        assert_eq!(c.hide_count(), 1);
        assert_eq!(c.on_grab_enter(), GrabHideAction::Noop);

        // Watchdog sees cursor visible twice -> increments count to 3.
        assert_eq!(
            c.on_watchdog_visible(),
            GrabHideAction::Apply {
                show_count: 0,
                hide: true
            }
        );
        assert_eq!(
            c.on_watchdog_visible(),
            GrabHideAction::Apply {
                show_count: 0,
                hide: true
            }
        );
        assert_eq!(c.hide_count(), 3);

        // System event re-asserts -> drains 3 shows and re-hides once (count back to 1).
        assert_eq!(
            c.on_system_reassert(),
            GrabHideAction::Apply {
                show_count: 3,
                hide: true
            }
        );
        assert_eq!(c.hide_count(), 1);

        // Watchdog caps at MAX_WATCHDOG_HIDE_STACK.
        for _ in 0..(MAX_WATCHDOG_HIDE_STACK + 5) {
            let _ = c.on_watchdog_visible();
        }
        assert_eq!(c.hide_count(), MAX_WATCHDOG_HIDE_STACK);
        assert_eq!(c.on_watchdog_visible(), GrabHideAction::Noop);

        // Ungrab drains exact hide_count.
        assert_eq!(
            c.on_ungrab(),
            GrabHideAction::Apply {
                show_count: MAX_WATCHDOG_HIDE_STACK,
                hide: false
            }
        );
        assert_eq!(c.hide_count(), 0);
        assert_eq!(c.on_ungrab(), GrabHideAction::Noop);
    }

    #[test]
    fn flags_decoder_ignores_mac_fn_key() {
        let mut dec = FlagsDecoder::new(0);
        // kVK_Function = 0x3F with kCGEventFlagMaskSecondaryFn (0x80_0000)
        let (evs, n) = dec.decode(0x3F, 0x0080_0000);
        assert_eq!(n, 0);
        assert_eq!(evs, [None, None]);
    }

    #[test]
    fn normalize_macos_origins_anchors_primary_and_rejects_unknown_display() {
        let current = vec![
            DisplayInfo {
                id: 10,
                name: "Built-in".into(),
                local_x: 0,
                local_y: 0,
                width: 1512,
                height: 982,
                scale: 2.0,
                primary: true,
            },
            DisplayInfo {
                id: 20,
                name: "External Vertical".into(),
                local_x: 1512,
                local_y: 0,
                width: 1080,
                height: 1920,
                scale: 2.0,
                primary: false,
            },
        ];

        // Owner's arrangement in Space coords: MacBook at (2328, 1080), Vertical at (3840, 0).
        let desired = vec![
            DisplayPosition {
                display_id: 10,
                local_x: 2328,
                local_y: 1080,
            },
            DisplayPosition {
                display_id: 20,
                local_x: 3840,
                local_y: 0,
            },
        ];

        let origins = normalize_macos_origins(&current, &desired).unwrap();
        assert_eq!(origins, vec![(10, 0, 0), (20, 1512, -1080)]);

        // Unknown display id fails cleanly.
        assert!(normalize_macos_origins(
            &current,
            &[DisplayPosition {
                display_id: 99,
                local_x: 0,
                local_y: 0,
            }]
        )
        .is_err());
    }
}
