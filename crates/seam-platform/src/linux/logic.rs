//! Linux decisions with no system calls in them, so they are tested on every development machine
//! and the backends only carry them out.
//!
//! The step-and-clamp cursor walk across monitors is not repeated here: Linux uses the same
//! function as macOS, `crate::macos::logic::step_logical_cursor_checked`.

use std::collections::BTreeSet;

use seam_proto::keymap::hid;
use seam_proto::{Button, DisplayInfo};

use crate::macos::logic::DisplayRect;

// ---------------------------------------------------------------------------
// Monitors and scale
// ---------------------------------------------------------------------------

/// One monitor as the display server reports it, in its own pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorPx {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// `Xft.dpi` from the X resource database, the one desktop-wide scale setting an X session has
/// (GNOME, KDE, Xfce and plain `xrdb` all write it). `None` when it is absent or not a number.
pub fn parse_xft_dpi(resources: &str) -> Option<f64> {
    resources.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim() != "Xft.dpi" {
            return None;
        }
        let dpi: f64 = value.trim().parse().ok()?;
        (dpi.is_finite() && dpi > 0.0).then_some(dpi)
    })
}

/// Scale of an X session: 96 DPI is 1.0. Kept to quarter steps and to the range other systems use,
/// so a font tweak such as 98 DPI does not shift every coordinate by two per cent.
pub fn scale_from_dpi(dpi: Option<f64>) -> f64 {
    let Some(dpi) = dpi else { return 1.0 };
    ((dpi / 96.0 * 4.0).round() / 4.0).clamp(1.0, 4.0)
}

/// A display id that survives restarts and re-plugging: FNV-1a of the connector name, never 0.
pub fn display_id_from_name(name: &str) -> u32 {
    let mut hash: u32 = 0x811C_9DC5;
    for byte in name.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash.max(1)
}

/// Monitors in pixels to Seam's logical displays. One scale for the whole desktop, which is what
/// an X session has. Exactly one display is primary: the flagged one, otherwise the first. Two
/// monitors showing the same area (mirroring) count once.
///
/// It is the edges that are scaled and rounded, and the size is what lies between them. Rounding
/// the position and the size each on its own would let two monitors that touch end up one unit
/// apart or one unit into each other at a scale such as 1.5, and the cursor could not cross.
pub fn monitors_to_displays(monitors: &[MonitorPx], scale: f64) -> Vec<DisplayInfo> {
    let scale = if scale.is_finite() && scale >= 1.0 { scale } else { 1.0 };
    let mut out: Vec<DisplayInfo> = Vec::new();
    let mut seen: Vec<(i32, i32, u32, u32)> = Vec::new();
    for m in monitors {
        if m.width == 0 || m.height == 0 || seen.contains(&(m.x, m.y, m.width, m.height)) {
            continue;
        }
        seen.push((m.x, m.y, m.width, m.height));
        let mut id = display_id_from_name(&m.name);
        while out.iter().any(|d| d.id == id) {
            id = id.wrapping_add(1).max(1);
        }
        let edge = |pixel: i64| (pixel as f64 / scale).round() as i64;
        let (left, top) = (edge(i64::from(m.x)), edge(i64::from(m.y)));
        let right = edge(i64::from(m.x) + i64::from(m.width));
        let bottom = edge(i64::from(m.y) + i64::from(m.height));
        out.push(DisplayInfo {
            id,
            name: m.name.clone(),
            local_x: left as i32,
            local_y: top as i32,
            width: (right - left).max(1) as u32,
            height: (bottom - top).max(1) as u32,
            scale: scale as f32,
            primary: m.primary,
        });
    }
    let primary = out.iter().position(|d| d.primary).unwrap_or(0);
    for (index, display) in out.iter_mut().enumerate() {
        display.primary = index == primary;
    }
    out
}

/// One output as a Wayland compositor describes it: `wl_output` for the pixels, `xdg-output` for
/// the place and size on the desktop. Any part may be missing on an old compositor.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WaylandOutput {
    /// Connector name such as `DP-1`; empty when the compositor does not tell.
    pub name: String,
    /// The compositor's number for the output, used only when there is no name.
    pub global: u32,
    /// Size of the current mode in pixels, before rotation.
    pub mode: Option<(i32, i32)>,
    /// The output is turned by 90 or 270 degrees.
    pub rotated: bool,
    /// Whole-number scale from `wl_output`, 1 when unknown.
    pub scale_factor: i32,
    /// Position from `wl_output.geometry`, the fallback for the logical position.
    pub position: (i32, i32),
    pub logical_position: Option<(i32, i32)>,
    pub logical_size: Option<(i32, i32)>,
}

/// Wayland outputs to Seam's logical displays. The logical size is what the compositor says
/// (`xdg-output`), which is what fractional scaling changes; without it, pixels divided by the
/// whole-number scale. Wayland has no primary monitor: the one at the origin is taken, otherwise
/// the first. Outputs that are not ready yet (no size) are left out.
pub fn wayland_outputs_to_displays(outputs: &[WaylandOutput]) -> Vec<DisplayInfo> {
    let mut out: Vec<DisplayInfo> = Vec::new();
    for output in outputs {
        let pixels = output.mode.map(|(w, h)| if output.rotated { (h, w) } else { (w, h) });
        let factor = output.scale_factor.max(1);
        let Some((width, height)) = output
            .logical_size
            .or(pixels.map(|(w, h)| (w / factor, h / factor)))
            .filter(|&(w, h)| w > 0 && h > 0)
        else {
            continue;
        };
        let (local_x, local_y) = output.logical_position.unwrap_or(output.position);
        let scale = match pixels {
            Some((w, _)) if w > 0 => ((f64::from(w) / f64::from(width)) * 100.0).round() / 100.0,
            _ => f64::from(factor),
        };
        let name = if output.name.is_empty() { format!("output-{}", output.global) } else { output.name.clone() };
        let mut id = display_id_from_name(&name);
        while out.iter().any(|d| d.id == id) {
            id = id.wrapping_add(1).max(1);
        }
        out.push(DisplayInfo {
            id,
            name,
            local_x,
            local_y,
            width: width as u32,
            height: height as u32,
            scale: scale.max(0.25) as f32,
            primary: false,
        });
    }
    let primary = out.iter().position(|d| d.local_x == 0 && d.local_y == 0).unwrap_or(0);
    if let Some(display) = out.get_mut(primary) {
        display.primary = true;
    }
    out
}

/// The same displays as rectangles for the cursor walk.
pub(crate) fn display_rects(displays: &[DisplayInfo]) -> Vec<DisplayRect> {
    displays
        .iter()
        .map(|d| DisplayRect {
            id: d.id,
            x: f64::from(d.local_x),
            y: f64::from(d.local_y),
            w: f64::from(d.width),
            h: f64::from(d.height),
            primary: d.primary,
        })
        .collect()
}

/// Bounding box of all displays as `(left, top, right, bottom)` in logical units.
pub(crate) fn desktop_bounds(displays: &[DisplayRect]) -> Option<(f64, f64, f64, f64)> {
    let mut it = displays.iter().filter(|d| d.w > 0.0 && d.h > 0.0);
    let first = it.next()?;
    let mut bounds = (first.x, first.y, first.x + first.w, first.y + first.h);
    for d in it {
        bounds.0 = bounds.0.min(d.x);
        bounds.1 = bounds.1.min(d.y);
        bounds.2 = bounds.2.max(d.x + d.w);
        bounds.3 = bounds.3.max(d.y + d.h);
    }
    Some(bounds)
}

/// Whether `point` lies on a display with at least `margin` to each of that display's edges.
pub(crate) fn well_inside_a_display(point: (f64, f64), displays: &[DisplayRect], margin: f64) -> bool {
    displays.iter().any(|d| {
        point.0 >= d.x + margin
            && point.0 < d.x + d.w - margin
            && point.1 >= d.y + margin
            && point.1 < d.y + d.h - margin
    })
}

// ---------------------------------------------------------------------------
// Buttons and wheel
// ---------------------------------------------------------------------------

/// What an X button number means. Buttons 4 to 7 are the wheel, one press per notch.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum XButton {
    Button(Button),
    /// Wheel notch in Seam's units: 120 per notch, `+dy` away from the user, `+dx` to the right.
    Wheel { dx: f32, dy: f32 },
}

pub fn x_button(detail: u32) -> Option<XButton> {
    Some(match detail {
        1 => XButton::Button(Button::Left),
        2 => XButton::Button(Button::Middle),
        3 => XButton::Button(Button::Right),
        4 => XButton::Wheel { dx: 0.0, dy: 120.0 },
        5 => XButton::Wheel { dx: 0.0, dy: -120.0 },
        6 => XButton::Wheel { dx: -120.0, dy: 0.0 },
        7 => XButton::Wheel { dx: 120.0, dy: 0.0 },
        8 => XButton::Button(Button::Back),
        9 => XButton::Button(Button::Forward),
        _ => return None,
    })
}

pub fn button_to_x(button: Button) -> u8 {
    match button {
        Button::Left => 1,
        Button::Middle => 2,
        Button::Right => 3,
        Button::Back => 8,
        Button::Forward => 9,
    }
}

/// Linux event code of a mouse button (`BTN_LEFT` and its neighbours).
pub fn button_to_evdev(button: Button) -> u16 {
    match button {
        Button::Left => 0x110,
        Button::Right => 0x111,
        Button::Middle => 0x112,
        Button::Back => 0x113,
        Button::Forward => 0x114,
    }
}

/// Pixels of a precise (trackpad) scroll that make one wheel notch: the value the Windows backend
/// uses, so the same gesture scrolls the same amount on both.
pub const PRECISE_PIXELS_PER_NOTCH: f64 = 40.0;

/// A broken or hostile peer must not make one event into thousands of wheel clicks.
const MAX_NOTCHES_PER_EVENT: f64 = 64.0;

/// Turns scroll amounts into whole steps and keeps the remainder for the next event.
///
/// The X server can only be given whole notches (a press of button 4 to 7). `uinput` takes 120ths
/// of a notch, so there the step is one unit and nothing is lost.
#[derive(Debug, Clone, Copy)]
pub struct WheelSteps {
    unit: f64,
    rem_x: f64,
    rem_y: f64,
}

impl WheelSteps {
    /// `unit` is the size of one output step in wheel units (120 = one notch).
    pub fn new(unit: f64) -> Self {
        Self { unit: unit.max(1.0), rem_x: 0.0, rem_y: 0.0 }
    }

    /// Returns whole steps `(x, y)` for this event, with Seam's signs.
    pub fn push(&mut self, dx: f64, dy: f64, precise: bool) -> (i32, i32) {
        let scale = if precise { 120.0 / PRECISE_PIXELS_PER_NOTCH } else { 1.0 };
        let dx = if dx.is_finite() { dx * scale } else { 0.0 };
        let dy = if dy.is_finite() { dy * scale } else { 0.0 };
        // A change of direction drops the old remainder, or the first step back would be eaten.
        if dx != 0.0 && self.rem_x != 0.0 && dx.signum() != self.rem_x.signum() {
            self.rem_x = 0.0;
        }
        if dy != 0.0 && self.rem_y != 0.0 && dy.signum() != self.rem_y.signum() {
            self.rem_y = 0.0;
        }
        self.rem_x += dx;
        self.rem_y += dy;
        let steps_x = (self.rem_x / self.unit).trunc();
        let steps_y = (self.rem_y / self.unit).trunc();
        self.rem_x -= steps_x * self.unit;
        self.rem_y -= steps_y * self.unit;
        // One event never turns into more than this many notches, whatever the step size.
        let most = MAX_NOTCHES_PER_EVENT * 120.0 / self.unit;
        (steps_x.clamp(-most, most) as i32, steps_y.clamp(-most, most) as i32)
    }
}

// ---------------------------------------------------------------------------
// Raw motion from the X server
// ---------------------------------------------------------------------------

/// Pull the X and Y values (valuators 0 and 1) out of an XInput2 raw event: `mask` says which
/// valuators are present and `values` lists them in order as 32.32 fixed point.
pub fn raw_xy(mask: &[u32], values: &[(i32, u32)]) -> (Option<f64>, Option<f64>) {
    let present = |bit: usize| mask.get(bit / 32).is_some_and(|word| word & (1 << (bit % 32)) != 0);
    let fixed = |index: usize| {
        values
            .get(index)
            .map(|&(integral, frac)| f64::from(integral) + f64::from(frac) / 4_294_967_296.0)
    };
    let x = if present(0) { fixed(0) } else { None };
    let y = if present(1) { fixed(usize::from(present(0))) } else { None };
    (x, y)
}

/// Movement to report for a pointer that only tells where it is (a tablet, a touch screen, the
/// pointer of a virtual machine): the change of position, and one unit outwards when it sits on
/// the outermost pixel of the desktop, because such a device cannot push against an edge.
pub fn absolute_device_delta(
    previous: Option<(f64, f64)>,
    position: (f64, f64),
    bounds: (f64, f64, f64, f64),
) -> (f64, f64) {
    let (mut dx, mut dy) = match previous {
        Some((px, py)) => (position.0 - px, position.1 - py),
        None => (0.0, 0.0),
    };
    let (left, top, right, bottom) = bounds;
    if position.0 <= left {
        dx = dx.min(-1.0);
    } else if position.0 >= right - 1.0 {
        dx = dx.max(1.0);
    }
    if position.1 <= top {
        dy = dy.min(-1.0);
    } else if position.1 >= bottom - 1.0 {
        dy = dy.max(1.0);
    }
    (dx, dy)
}

// ---------------------------------------------------------------------------
// Motion while this computer's pointer is held (X11)
// ---------------------------------------------------------------------------

/// Turns the positions the X server reports during a pointer grab into exact movement.
///
/// While another computer has the cursor, this computer's hidden pointer is kept near a park
/// point so it never runs into a screen edge. Each time it strays, it is warped back. The warp
/// produces a motion event of its own, and events that were already on their way still carry
/// positions from before the warp. Every X event carries the number of the last request the
/// server had processed for this client, so the warp's own event is the first motion event whose
/// number has reached the warp request: it moves the reference point and is not movement.
/// Everything else is the difference from the previous position. Nothing is counted twice and
/// nothing is lost, whatever the mouse does in between.
#[derive(Debug, Clone)]
pub struct GrabMotion {
    park: (i32, i32),
    last: (i32, i32),
    pending_warp: Option<u16>,
    stray: i32,
}

/// What to do after one motion event during a grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrabStep {
    /// Movement in pixels, `None` for the warp's own event.
    pub delta: Option<(i32, i32)>,
    /// The pointer strayed far enough: warp it to the park point and call
    /// [`GrabMotion::note_warp`] with the number of that request.
    pub warp: bool,
}

impl GrabMotion {
    /// `at` is where the pointer was when the grab began; `stray` is how far from the park point
    /// it may go before it is warped back.
    pub fn new(park: (i32, i32), at: (i32, i32), stray: i32) -> Self {
        Self { park, last: at, pending_warp: None, stray: stray.max(1) }
    }

    pub fn park(&self) -> (i32, i32) {
        self.park
    }

    /// A warp to the park point was sent as request number `sequence` (its low 16 bits).
    pub fn note_warp(&mut self, sequence: u16) {
        self.pending_warp = Some(sequence);
    }

    pub fn on_motion(&mut self, sequence: u16, position: (i32, i32)) -> GrabStep {
        if let Some(warp) = self.pending_warp {
            // Sequence numbers wrap at 65536; "reached" is within half the circle ahead.
            if sequence.wrapping_sub(warp) < 0x8000 {
                self.pending_warp = None;
                self.last = position;
                return GrabStep { delta: None, warp: false };
            }
        }
        let delta = (position.0 - self.last.0, position.1 - self.last.1);
        self.last = position;
        let strayed = (position.0 - self.park.0).abs() > self.stray
            || (position.1 - self.park.1).abs() > self.stray;
        GrabStep {
            delta: (delta != (0, 0)).then_some(delta),
            warp: strayed && self.pending_warp.is_none(),
        }
    }
}

// ---------------------------------------------------------------------------
// Keys
// ---------------------------------------------------------------------------

/// Keys this computer's user holds, and the emergency exit `Ctrl+Alt+Shift+Esc`.
///
/// Fed with every key event whether or not the pointer is held, so modifiers pressed before the
/// cursor crossed away still count.
#[derive(Debug, Default, Clone)]
pub struct KeyTracker {
    held: BTreeSet<u16>,
}

impl KeyTracker {
    /// Record one key event. Returns `true` when this press completes the emergency exit.
    pub fn on_key(&mut self, usage: u16, down: bool) -> bool {
        if down {
            self.held.insert(usage);
        } else {
            self.held.remove(&usage);
        }
        down && usage == hid::KEY_ESCAPE && self.modifiers_for_emergency()
    }

    fn either(&self, left: u16, right: u16) -> bool {
        self.held.contains(&left) || self.held.contains(&right)
    }

    fn modifiers_for_emergency(&self) -> bool {
        self.either(hid::KEY_LEFT_CONTROL, hid::KEY_RIGHT_CONTROL)
            && self.either(hid::KEY_LEFT_ALT, hid::KEY_RIGHT_ALT)
            && self.either(hid::KEY_LEFT_SHIFT, hid::KEY_RIGHT_SHIFT)
    }

    pub fn is_held(&self, usage: u16) -> bool {
        self.held.contains(&usage)
    }

    pub fn clear(&mut self) {
        self.held.clear();
    }
}

// ---------------------------------------------------------------------------
// The virtual pointer of a Wayland session (uinput)
// ---------------------------------------------------------------------------

/// Largest value of the virtual pointer's axes. The compositor stretches the axis range over the
/// whole desktop, so the number itself only sets the precision.
pub const ABS_AXIS_MAX: i32 = 65_535;

/// Where on the virtual pointer's axes a desktop point lies. `bounds` is the bounding box of all
/// displays. The centre of logical pixel `n` of `w` is `(n + 0.5) / w` of the range.
pub fn abs_axis_position(point: (f64, f64), bounds: (f64, f64, f64, f64)) -> (i32, i32) {
    let (left, top, right, bottom) = bounds;
    let axis = |value: f64, low: f64, high: f64| {
        let span = (high - low).max(1.0);
        let unit = ((value.floor() - low + 0.5) / span).clamp(0.0, 1.0);
        (unit * f64::from(ABS_AXIS_MAX)).round() as i32
    };
    (axis(point.0, left, right), axis(point.1, top, bottom))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, y: i32, width: u32, height: u32, primary: bool) -> MonitorPx {
        MonitorPx { name: name.into(), x, y, width, height, primary }
    }

    #[test]
    fn xft_dpi_is_read_from_the_resource_database() {
        let db = "Xcursor.size:\t48\nXft.dpi:\t192\nXft.antialias:\t1\n";
        assert_eq!(parse_xft_dpi(db), Some(192.0));
        assert_eq!(parse_xft_dpi("Xft.dpi: 120.5"), Some(120.5));
        assert_eq!(parse_xft_dpi("Xft.dpi: big"), None);
        assert_eq!(parse_xft_dpi("Xft.dpi: 0"), None);
        assert_eq!(parse_xft_dpi("*dpi: 144"), None);
        assert_eq!(parse_xft_dpi(""), None);
    }

    #[test]
    fn scale_follows_dpi_in_quarter_steps() {
        assert_eq!(scale_from_dpi(None), 1.0);
        assert_eq!(scale_from_dpi(Some(96.0)), 1.0);
        assert_eq!(scale_from_dpi(Some(98.0)), 1.0);
        assert_eq!(scale_from_dpi(Some(120.0)), 1.25);
        assert_eq!(scale_from_dpi(Some(144.0)), 1.5);
        assert_eq!(scale_from_dpi(Some(192.0)), 2.0);
        assert_eq!(scale_from_dpi(Some(72.0)), 1.0);
        assert_eq!(scale_from_dpi(Some(1000.0)), 4.0);
    }

    #[test]
    fn display_ids_are_stable_distinct_and_never_zero() {
        assert_eq!(display_id_from_name("DP-1"), display_id_from_name("DP-1"));
        assert_ne!(display_id_from_name("DP-1"), display_id_from_name("DP-2"));
        assert_ne!(display_id_from_name(""), 0);
    }

    #[test]
    fn monitors_become_logical_displays_with_one_primary() {
        let displays = monitors_to_displays(
            &[
                monitor("eDP-1", 0, 0, 3840, 2160, false),
                monitor("HDMI-1", 3840, 0, 1920, 1080, true),
            ],
            2.0,
        );
        assert_eq!(displays.len(), 2);
        assert_eq!((displays[0].local_x, displays[0].width, displays[0].height), (0, 1920, 1080));
        assert_eq!((displays[1].local_x, displays[1].width, displays[1].height), (1920, 960, 540));
        assert_eq!(displays[0].scale, 2.0);
        assert!(!displays[0].primary && displays[1].primary);

        // No primary flagged: the first one is.
        let displays = monitors_to_displays(
            &[monitor("A", 0, 0, 800, 600, false), monitor("B", 800, 0, 800, 600, false)],
            1.0,
        );
        assert!(displays[0].primary && !displays[1].primary);
    }

    /// LNX-06. Monitors that touch in pixels touch in logical units at every scale, and the
    /// cursor walks across all of them.
    #[test]
    fn monitors_that_touch_still_touch_at_a_fractional_scale() {
        use crate::macos::logic::step_logical_cursor_checked;
        for width in [1366u32, 1280, 1600, 1920, 2560, 3440] {
            for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.5] {
                let monitors: Vec<MonitorPx> = (0..3)
                    .map(|index| monitor(&format!("M{index}"), index * width as i32, 0, width, 768, index == 0))
                    .collect();
                let displays = monitors_to_displays(&monitors, scale);
                for pair in displays.windows(2) {
                    assert_eq!(
                        pair[0].local_x + pair[0].width as i32,
                        pair[1].local_x,
                        "{width} px at {scale}: {pair:?}"
                    );
                }
                // From the first monitor all the way to the right edge of the third.
                let rects = display_rects(&displays);
                let outcome = step_logical_cursor_checked(&rects, displays[0].id, 10.0, 100.0, 100_000.0, 0.0);
                assert_eq!(outcome.display_id, displays[2].id, "{width} px at {scale}");
                assert_eq!(outcome.x, f64::from(displays[2].width) - 1.0, "{width} px at {scale}");
                // And back.
                let outcome = step_logical_cursor_checked(&rects, displays[2].id, 10.0, 100.0, -100_000.0, 0.0);
                assert_eq!((outcome.display_id, outcome.x), (displays[0].id, 0.0), "{width} px at {scale}");
            }
        }
        // One above the other, and a monitor to the left of the primary (negative positions).
        let displays = monitors_to_displays(
            &[
                monitor("top", 0, 0, 1366, 767, true),
                monitor("bottom", 0, 767, 1366, 767, false),
                monitor("left", -1365, 0, 1365, 767, false),
            ],
            1.5,
        );
        assert_eq!(displays[0].local_y + displays[0].height as i32, displays[1].local_y);
        assert_eq!(displays[2].local_x + displays[2].width as i32, displays[0].local_x);
    }

    #[test]
    fn mirrored_and_empty_monitors_are_not_displays() {
        let displays = monitors_to_displays(
            &[
                monitor("A", 0, 0, 1920, 1080, true),
                monitor("B", 0, 0, 1920, 1080, false),
                monitor("C", 1920, 0, 0, 0, false),
            ],
            1.0,
        );
        assert_eq!(displays.len(), 1);
        assert_eq!(displays[0].name, "A");
    }

    #[test]
    fn two_monitors_with_one_name_get_different_ids() {
        let displays = monitors_to_displays(
            &[monitor("X", 0, 0, 800, 600, true), monitor("X", 800, 0, 800, 600, false)],
            1.0,
        );
        assert_ne!(displays[0].id, displays[1].id);
    }

    #[test]
    fn wayland_outputs_use_the_compositors_logical_size() {
        let displays = wayland_outputs_to_displays(&[
            // 4K at 150 %: the compositor says 2560 x 1440 logical.
            WaylandOutput {
                name: "DP-1".into(),
                mode: Some((3840, 2160)),
                scale_factor: 2,
                logical_position: Some((1920, 0)),
                logical_size: Some((2560, 1440)),
                ..Default::default()
            },
            WaylandOutput {
                name: "eDP-1".into(),
                mode: Some((1920, 1080)),
                scale_factor: 1,
                logical_position: Some((0, 0)),
                logical_size: Some((1920, 1080)),
                ..Default::default()
            },
        ]);
        assert_eq!(displays.len(), 2);
        assert_eq!((displays[0].local_x, displays[0].width, displays[0].height), (1920, 2560, 1440));
        assert_eq!(displays[0].scale, 1.5);
        assert_eq!(displays[1].scale, 1.0);
        assert!(!displays[0].primary && displays[1].primary, "the output at the origin is primary");
        assert_eq!(displays[0].id, display_id_from_name("DP-1"));
    }

    #[test]
    fn wayland_outputs_without_xdg_output_fall_back_to_pixels_and_scale() {
        let displays = wayland_outputs_to_displays(&[
            WaylandOutput {
                global: 7,
                mode: Some((1080, 1920)),
                rotated: true,
                scale_factor: 2,
                position: (100, 50),
                ..Default::default()
            },
            // Announced but not described yet.
            WaylandOutput { name: "HDMI-A-1".into(), scale_factor: 1, ..Default::default() },
        ]);
        assert_eq!(displays.len(), 1);
        let d = &displays[0];
        assert_eq!((d.local_x, d.local_y, d.width, d.height, d.scale), (100, 50, 960, 540, 2.0));
        assert_eq!(d.name, "output-7");
        assert!(d.primary, "the only display is primary wherever it is");
        assert!(wayland_outputs_to_displays(&[]).is_empty());
    }

    #[test]
    fn desktop_bounds_cover_every_display() {
        let displays = monitors_to_displays(
            &[monitor("A", 0, 300, 1920, 1080, true), monitor("B", 1920, 0, 2560, 1440, false)],
            1.0,
        );
        assert_eq!(desktop_bounds(&display_rects(&displays)), Some((0.0, 0.0, 4480.0, 1440.0)));
        assert_eq!(desktop_bounds(&[]), None);
    }

    #[test]
    fn a_point_near_any_edge_of_its_display_is_not_well_inside() {
        let displays = display_rects(&monitors_to_displays(
            &[monitor("A", 0, 0, 1920, 1080, true), monitor("B", 1920, 0, 1280, 720, false)],
            1.0,
        ));
        assert!(well_inside_a_display((960.0, 540.0), &displays, 24.0));
        assert!(well_inside_a_display((2500.0, 300.0), &displays, 24.0));
        // Near the outer edges, and near the edge the two displays share.
        for point in [(10.0, 540.0), (960.0, 5.0), (960.0, 1070.0), (3190.0, 300.0), (1910.0, 300.0), (1930.0, 300.0)] {
            assert!(!well_inside_a_display(point, &displays, 24.0), "{point:?}");
        }
        // Below the smaller display there is no display at all.
        assert!(!well_inside_a_display((2500.0, 900.0), &displays, 24.0));
        assert!(!well_inside_a_display((960.0, 540.0), &[], 24.0));
    }

    #[test]
    fn x_buttons_map_both_ways_and_the_wheel_is_buttons_four_to_seven() {
        for button in [Button::Left, Button::Right, Button::Middle, Button::Back, Button::Forward] {
            assert_eq!(x_button(u32::from(button_to_x(button))), Some(XButton::Button(button)));
        }
        assert_eq!(x_button(4), Some(XButton::Wheel { dx: 0.0, dy: 120.0 }));
        assert_eq!(x_button(5), Some(XButton::Wheel { dx: 0.0, dy: -120.0 }));
        assert_eq!(x_button(6), Some(XButton::Wheel { dx: -120.0, dy: 0.0 }));
        assert_eq!(x_button(7), Some(XButton::Wheel { dx: 120.0, dy: 0.0 }));
        assert_eq!(x_button(0), None);
        assert_eq!(x_button(10), None);
        assert_eq!(button_to_evdev(Button::Left), 0x110);
        assert_eq!(button_to_evdev(Button::Forward), 0x114);
    }

    #[test]
    fn wheel_steps_keep_the_remainder_and_drop_it_on_a_turn() {
        let mut notches = WheelSteps::new(120.0);
        assert_eq!(notches.push(0.0, 120.0, false), (0, 1));
        assert_eq!(notches.push(0.0, -240.0, false), (0, -2));
        // A high-resolution wheel: four quarter notches make one.
        assert_eq!(notches.push(0.0, 30.0, false), (0, 0));
        assert_eq!(notches.push(0.0, 30.0, false), (0, 0));
        assert_eq!(notches.push(0.0, 30.0, false), (0, 0));
        assert_eq!(notches.push(0.0, 30.0, false), (0, 1));
        // Turning back does not have to undo the remainder first.
        assert_eq!(notches.push(0.0, 100.0, false), (0, 0));
        assert_eq!(notches.push(0.0, -120.0, false), (0, -1));
        // A trackpad: 40 pixels are one notch.
        let mut notches = WheelSteps::new(120.0);
        assert_eq!(notches.push(20.0, 0.0, true), (0, 0));
        assert_eq!(notches.push(20.0, 0.0, true), (1, 0));
        // 120ths of a notch pass straight through.
        let mut fine = WheelSteps::new(1.0);
        assert_eq!(fine.push(0.0, 30.0, false), (0, 30));
        assert_eq!(fine.push(10.0, 0.0, true), (30, 0));
        assert_eq!(fine.push(f64::NAN, f64::INFINITY, false), (0, 0));
        // One whole notch is 120 fine steps, and three notches at once are 360: the limit is
        // counted in notches, not in steps.
        assert_eq!(fine.push(0.0, 120.0, false), (0, 120));
        assert_eq!(fine.push(0.0, -360.0, false), (0, -360));
        assert_eq!(fine.push(0.0, 1.0e9, false), (0, 64 * 120));
        let mut notches = WheelSteps::new(120.0);
        assert_eq!(notches.push(1.0e9, 0.0, false), (64, 0));
    }

    #[test]
    fn raw_values_are_read_by_their_mask() {
        let one_and_a_half = (1, 0x8000_0000);
        let minus_two = (-2, 0);
        assert_eq!(raw_xy(&[0b11], &[one_and_a_half, minus_two]), (Some(1.5), Some(-2.0)));
        assert_eq!(raw_xy(&[0b10], &[minus_two]), (None, Some(-2.0)));
        assert_eq!(raw_xy(&[0b01], &[one_and_a_half]), (Some(1.5), None));
        // Only a scroll valuator: no movement.
        assert_eq!(raw_xy(&[0b100], &[one_and_a_half]), (None, None));
        assert_eq!(raw_xy(&[], &[]), (None, None));
    }

    #[test]
    fn an_absolute_device_pushes_outwards_on_the_outermost_pixel() {
        let bounds = (0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(absolute_device_delta(Some((100.0, 100.0)), (110.0, 95.0), bounds), (10.0, -5.0));
        assert_eq!(absolute_device_delta(None, (500.0, 500.0), bounds), (0.0, 0.0));
        assert_eq!(absolute_device_delta(Some((1919.0, 500.0)), (1919.0, 500.0), bounds), (1.0, 0.0));
        assert_eq!(absolute_device_delta(Some((5.0, 500.0)), (0.0, 500.0), bounds), (-5.0, 0.0));
        assert_eq!(absolute_device_delta(Some((500.0, 0.0)), (500.0, 0.0), bounds), (0.0, -1.0));
        assert_eq!(absolute_device_delta(Some((500.0, 1079.0)), (500.0, 1079.0), bounds), (0.0, 1.0));
    }

    #[test]
    fn grab_motion_counts_every_pixel_once_across_a_warp() {
        // Parked at (500, 500); the grab began with the pointer at the right edge.
        let mut grab = GrabMotion::new((500, 500), (1919, 300), 100);
        grab.note_warp(10);
        // Still on its way from before the warp: real movement from the old place.
        assert_eq!(grab.on_motion(9, (1917, 301)), GrabStep { delta: Some((-2, 1)), warp: false });
        // The warp's own event moves the reference and is not movement.
        assert_eq!(grab.on_motion(10, (500, 500)), GrabStep { delta: None, warp: false });
        // Movement near the park point.
        assert_eq!(grab.on_motion(10, (510, 505)), GrabStep { delta: Some((10, 5)), warp: false });
        // Far enough: ask for a warp, once.
        assert_eq!(grab.on_motion(10, (640, 505)), GrabStep { delta: Some((130, 0)), warp: true });
        grab.note_warp(11);
        assert_eq!(grab.on_motion(10, (700, 505)), GrabStep { delta: Some((60, 0)), warp: false });
        assert_eq!(grab.on_motion(11, (500, 500)), GrabStep { delta: None, warp: false });
        assert_eq!(grab.on_motion(11, (497, 500)), GrabStep { delta: Some((-3, 0)), warp: false });
        // In all: -2+10+130+60-3 = 195 right, 1+5 = 6 down, exactly what the hand did.
    }

    #[test]
    fn grab_motion_survives_the_sequence_number_wrapping() {
        let mut grab = GrabMotion::new((500, 500), (800, 500), 100);
        grab.note_warp(2);
        // 65534 is before 2 on the circle.
        assert_eq!(grab.on_motion(65534, (801, 500)).delta, Some((1, 0)));
        assert_eq!(grab.on_motion(3, (500, 500)).delta, None);
        assert_eq!(grab.on_motion(3, (501, 500)).delta, Some((1, 0)));
    }

    #[test]
    fn grab_motion_reports_no_movement_for_an_event_that_did_not_move() {
        let mut grab = GrabMotion::new((500, 500), (500, 500), 100);
        assert_eq!(grab.on_motion(1, (500, 500)), GrabStep { delta: None, warp: false });
    }

    #[test]
    fn emergency_exit_needs_all_three_modifiers_and_then_escape() {
        let mut keys = KeyTracker::default();
        assert!(!keys.on_key(hid::KEY_ESCAPE, true));
        assert!(!keys.on_key(hid::KEY_ESCAPE, false));
        assert!(!keys.on_key(hid::KEY_LEFT_CONTROL, true));
        assert!(!keys.on_key(hid::KEY_RIGHT_ALT, true));
        assert!(!keys.on_key(hid::KEY_ESCAPE, true), "Shift is missing");
        assert!(!keys.on_key(hid::KEY_ESCAPE, false));
        assert!(!keys.on_key(hid::KEY_RIGHT_SHIFT, true));
        assert!(keys.on_key(hid::KEY_ESCAPE, true));
        assert!(!keys.on_key(hid::KEY_ESCAPE, false), "a release never triggers it");
        assert!(!keys.on_key(hid::KEY_A, true), "only Escape triggers it");
        assert!(!keys.on_key(hid::KEY_LEFT_CONTROL, false));
        assert!(!keys.on_key(hid::KEY_ESCAPE, true), "Ctrl was let go");
        assert!(keys.is_held(hid::KEY_RIGHT_SHIFT));
        keys.clear();
        assert!(!keys.is_held(hid::KEY_RIGHT_SHIFT));
    }

    #[test]
    fn the_virtual_pointer_spreads_its_axes_over_the_whole_desktop() {
        let bounds = (0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(abs_axis_position((0.0, 0.0), bounds), (17, 30));
        assert_eq!(abs_axis_position((1919.0, 1079.0), bounds), (65518, 65505));
        assert_eq!(abs_axis_position((960.0, 540.0), bounds), (32785, 32798));
        // Outside the desktop is clamped to it.
        assert_eq!(abs_axis_position((-50.0, 5000.0), bounds), (0, 65535));
        // Each logical pixel has its own axis value, so no two pixels collapse into one.
        let mut previous = -1;
        for x in 0..7680 {
            let (ax, _) = abs_axis_position((f64::from(x), 0.0), (0.0, 0.0, 7680.0, 2160.0));
            assert!(ax > previous, "pixel {x}");
            previous = ax;
        }
        // A desktop whose box does not start at zero.
        assert_eq!(abs_axis_position((-1920.0, 0.0), (-1920.0, 0.0, 1920.0, 1080.0)).0, 9);
    }
}
