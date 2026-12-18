//! The picture of a focus cue as premultiplied pixels (`0xAARRGGBB`), drawn for one monitor at
//! its own scale.
//!
//! Seam's only accent is white light. White does not show on a white window, so every light
//! stands in a faint dark halo: on dark it glows, on light it reads as a soft shade with a bright
//! rim.

use seam_proto::DisplayInfo;

use super::{CueIcon, CuePlace};
use crate::layout::Edge;

/// Coverage of a line of text, one byte per pixel, as the system's own font renderer made it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextMask {
    pub w: u32,
    pub h: u32,
    pub coverage: Vec<u8>,
}

// Sizes in logical units, the same on every monitor.
const EDGE_HALF: f64 = 260.0;
const EDGE_DEPTH: f64 = 72.0;
const RING_RADIUS: f32 = 40.0;
const RING_REACH: f64 = 78.0;
const PILL_HEIGHT: f64 = 40.0;
const PILL_SIDE: f64 = 16.0;
const PILL_GAP: f64 = 10.0;
const PILL_ICON: f64 = 16.0;
const PILL_SHADOW: f64 = 26.0;
/// From the bottom of the display to the bottom of the message, clear of a taskbar or dock.
const PILL_BOTTOM: f64 = 96.0;
const TEXT_SIZE: f64 = 14.0;

#[derive(Debug, Clone, PartialEq)]
enum Art {
    Edge { edge: Edge, centre: f32 },
    Ring { cx: f32, cy: f32 },
    Pill { icon: CueIcon, text: TextMask },
}

/// What to put on one display, in that display's physical pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct CuePicture {
    pub display_id: u32,
    /// Offset from the display's top-left corner.
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    screen: (i32, i32),
    scale: f32,
    edge: Option<Edge>,
    art: Art,
}

fn scale_of(screen: &DisplayInfo) -> f64 {
    let scale = f64::from(screen.scale);
    if scale.is_finite() { scale.clamp(0.5, 8.0) } else { 1.0 }
}

fn screen_px(screen: &DisplayInfo, scale: f64) -> (i32, i32) {
    let px = |v: u32| (f64::from(v) * scale).round().clamp(1.0, 65_535.0) as i32;
    (px(screen.width), px(screen.height))
}

/// `[from, to)` in pixels for a span of logical units, inside `0..size`, never empty.
fn span(from: f64, to: f64, scale: f64, size: i32) -> (i32, u32) {
    let a = ((from * scale).round() as i32).clamp(0, size - 1);
    let b = ((to * scale).round() as i32).clamp(a + 1, size);
    (a, (b - a) as u32)
}

impl CuePicture {
    pub fn arrival(screen: &DisplayInfo, place: CuePlace) -> Self {
        let scale = scale_of(screen);
        let (sw, sh) = screen_px(screen, scale);
        let (x, y, w, h, edge, art) = match place {
            CuePlace::Edge { edge, at } => {
                let sides = matches!(edge, Edge::Left | Edge::Right);
                let (along_px, across_px) = if sides { (sh, sw) } else { (sw, sh) };
                let (from, len) = span(at - EDGE_HALF, at + EDGE_HALF, scale, along_px);
                let depth = ((EDGE_DEPTH * scale).round() as i32).clamp(1, across_px);
                let far = across_px - depth;
                let centre = (at * scale) as f32 - from as f32;
                let (x, y, w, h) = match edge {
                    Edge::Left => (0, from, depth as u32, len),
                    Edge::Right => (far, from, depth as u32, len),
                    Edge::Top => (from, 0, len, depth as u32),
                    Edge::Bottom => (from, far, len, depth as u32),
                };
                (x, y, w, h, Some(edge), Art::Edge { edge, centre })
            }
            CuePlace::Point { x: px, y: py } => {
                let (x, w) = span(px - RING_REACH, px + RING_REACH, scale, sw);
                let (y, h) = span(py - RING_REACH, py + RING_REACH, scale, sh);
                let (cx, cy) = ((px * scale) as f32 - x as f32, (py * scale) as f32 - y as f32);
                (x, y, w, h, None, Art::Ring { cx, cy })
            }
        };
        Self { display_id: screen.id, x, y, w, h, screen: (sw, sh), scale: scale as f32, edge, art }
    }

    /// The font size for [`Self::notice`] on `screen`, in pixels.
    pub fn text_px(screen: &DisplayInfo) -> f32 {
        (TEXT_SIZE * scale_of(screen)) as f32
    }

    /// The widest text [`Self::notice`] accepts on `screen`, in pixels.
    pub fn max_text_px(screen: &DisplayInfo) -> u32 {
        let scale = scale_of(screen);
        let room = f64::from(screen.width) - 2.0 * (PILL_SIDE + PILL_SHADOW) - PILL_ICON - PILL_GAP;
        (room * scale).floor().max(0.0) as u32
    }

    /// A short message near the bottom of `screen`. `None` when it does not fit there.
    pub fn notice(screen: &DisplayInfo, icon: CueIcon, text: TextMask) -> Option<Self> {
        let scale = scale_of(screen);
        let (sw, sh) = screen_px(screen, scale);
        if text.w == 0 || text.h == 0 || text.coverage.len() != text.w as usize * text.h as usize {
            return None;
        }
        let px = |v: f64| (v * scale).round() as i32;
        let w = 2 * (px(PILL_SHADOW) + px(PILL_SIDE)) + px(PILL_ICON) + px(PILL_GAP) + text.w as i32;
        let h = 2 * px(PILL_SHADOW) + px(PILL_HEIGHT);
        if w > sw || h > sh || text.h as i32 > px(PILL_HEIGHT) {
            return None;
        }
        let x = (sw - w) / 2;
        let y = (sh - px(PILL_BOTTOM) - px(PILL_HEIGHT) - px(PILL_SHADOW)).clamp(0, sh - h);
        Some(Self {
            display_id: screen.id,
            x,
            y,
            w: w as u32,
            h: h as u32,
            screen: (sw, sh),
            scale: scale as f32,
            edge: None,
            art: Art::Pill { icon, text },
        })
    }

    /// The top-left corner on a display that is really `w` by `h` pixels. Rounding can make that
    /// one pixel more or less than scale times size; the light must still touch its edge. `None`
    /// when the display is another size altogether: it changed since the picture was made.
    pub fn origin_on(&self, w: i32, h: i32) -> Option<(i32, i32)> {
        let (sw, sh) = self.screen;
        if (w - sw).abs() > 2 || (h - sh).abs() > 2 || self.w as i32 > w || self.h as i32 > h {
            return None;
        }
        let x = if self.edge == Some(Edge::Right) { w - self.w as i32 } else { self.x.min(w - self.w as i32) };
        let y = if self.edge == Some(Edge::Bottom) { h - self.h as i32 } else { self.y.min(h - self.h as i32) };
        Some((x, y))
    }

    /// Whether the pixels change with the spread of the light, or only with its opacity.
    pub fn moves(&self) -> bool {
        !matches!(self.art, Art::Pill { .. })
    }

    /// For a system that scales the finished picture instead of drawing it again: the point that
    /// stays in place, as a fraction of the size, and the directions that grow.
    pub fn growth(&self) -> Option<((f32, f32), (bool, bool))> {
        let (w, h) = (self.w as f32, self.h as f32);
        match self.art {
            Art::Edge { edge: Edge::Left | Edge::Right, centre } => Some(((0.5, centre / h), (false, true))),
            Art::Edge { centre, .. } => Some(((centre / w, 0.5), (true, false))),
            Art::Ring { cx, cy } => Some(((cx / w, cy / h), (true, true))),
            Art::Pill { .. } => None,
        }
    }

    /// Draw the picture, top row first. `out` is resized to `w * h`.
    pub fn paint(&self, spread: f32, out: &mut Vec<u32>) {
        out.clear();
        out.resize(self.w as usize * self.h as usize, 0);
        let spread = if spread.is_finite() { spread.clamp(0.05, 1.0) } else { 1.0 };
        match &self.art {
            Art::Edge { edge, centre } => self.paint_edge(*edge, *centre, spread, out),
            Art::Ring { cx, cy } => self.paint_ring(*cx, *cy, spread, out),
            Art::Pill { icon, text } => self.paint_pill(*icon, text, out),
        }
    }

    fn paint_edge(&self, edge: Edge, centre: f32, spread: f32, out: &mut [u32]) {
        let sides = matches!(edge, Edge::Left | Edge::Right);
        let (w, h) = (self.w as usize, self.h as usize);
        let (along, depth) = if sides { (h, w) } else { (w, h) };
        let half = EDGE_HALF as f32 * self.scale * spread;
        let along: Vec<f32> = (0..along).map(|i| bell((i as f32 + 0.5 - centre) / half)).collect();
        // Light by distance from the edge of the screen, in quarter pixels.
        let line: Vec<(f32, f32)> = (0..=depth * 4)
            .map(|i| {
                let v = i as f32 / 4.0 / self.scale;
                let end = 1.0 - smooth(v / EDGE_DEPTH as f32);
                let rim = 0.52 * (-(v / 3.0).powi(2)).exp();
                let light = (rim + 0.48 * (-v / 17.0).exp()) * end;
                let dark = 0.52 * (-v / 22.0).exp() * end;
                (light, dark)
            })
            .collect();
        for y in 0..h {
            for x in 0..w {
                let (i, v) = if sides { (y, x) } else { (x, y) };
                let v = if matches!(edge, Edge::Right | Edge::Bottom) { depth - 1 - v } else { v };
                let a = along[i];
                // The light is deepest where the cursor came in: a lens, not a bar.
                let v = (v as f32 + 0.5) * 4.0 / (0.35 + 0.65 * a);
                if a <= 0.0 || v as usize >= depth * 4 {
                    continue;
                }
                let (light, dark) = sample(&line, v);
                out[y * w + x] = glow(light * a, dark * a, x, y);
            }
        }
    }

    fn paint_ring(&self, cx: f32, cy: f32, spread: f32, out: &mut [u32]) {
        let radius = RING_RADIUS * spread;
        let reach = RING_REACH as f32;
        // By distance in quarter pixels: the picture is round, so one line of it is enough.
        let steps = (reach * self.scale * 4.0).ceil() as usize + 2;
        let line: Vec<(f32, f32)> = (0..steps)
            .map(|i| {
                let r = i as f32 / 4.0 / self.scale;
                let end = 1.0 - smooth((r - radius) / (reach - radius));
                let off = r - radius;
                let rim = 0.60 * (-(off / 1.9).powi(2)).exp();
                // More light outside than inside: the middle, where the pointer is, stays clear.
                let soft = if off < 0.0 { 9.0 } else { 14.0 };
                let light = (rim + 0.30 * (-(off / soft).powi(2)).exp()) * end;
                let dark = 0.34 * (-(off / (soft * 1.35)).powi(2)).exp() * end;
                (light, dark)
            })
            .collect();
        for y in 0..self.h as usize {
            let dy = y as f32 + 0.5 - cy;
            for x in 0..self.w as usize {
                let dx = x as f32 + 0.5 - cx;
                let at = (dx * dx + dy * dy).sqrt() * 4.0;
                if at as usize + 1 >= steps {
                    continue;
                }
                let (light, dark) = sample(&line, at);
                out[y * self.w as usize + x] = glow(light, dark, x, y);
            }
        }
    }

    fn paint_pill(&self, icon: CueIcon, text: &TextMask, out: &mut [u32]) {
        let s = self.scale;
        let px = |v: f64| (v as f32 * s).round();
        let (w, h) = (self.w as f32, self.h as f32);
        let shadow = px(PILL_SHADOW);
        let pen = s.max(1.0);
        let (half_w, half_h) = (w / 2.0 - shadow, h / 2.0 - shadow);
        let (icon_cx, icon_cy) = (shadow + px(PILL_SIDE) + px(PILL_ICON) / 2.0, h / 2.0);
        let text_x = (shadow + px(PILL_SIDE) + px(PILL_ICON) + px(PILL_GAP)) as usize;
        let text_y = (self.h.saturating_sub(text.h) / 2) as usize;
        for y in 0..self.h as usize {
            for x in 0..self.w as usize {
                let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                let d = rounded(fx - w / 2.0, fy - h / 2.0, half_w, half_h, half_h);
                let body = (0.5 - d).clamp(0.0, 1.0);
                // A hairline just inside the rim keeps the shape on a black desktop.
                let line = body * (1.0 - ((d + 0.6 * pen).abs() / (0.9 * pen)).clamp(0.0, 1.0));
                // The shadow falls a little downwards and ends inside the window.
                let sd = rounded(fx - w / 2.0, fy - h / 2.0 - 4.0 * s, half_w, half_h, half_h);
                let fall = 1.0 - smooth(sd.max(0.0) / (shadow - 4.0 * s).max(1.0));
                let shade = 0.30 * fall * fall * fall;
                let ink = {
                    let in_icon = icon_ink(icon, (fx - icon_cx) / s, (fy - icon_cy) / s, s);
                    let in_text = (x.checked_sub(text_x))
                        .zip(y.checked_sub(text_y))
                        .filter(|(tx, ty)| *tx < text.w as usize && *ty < text.h as usize)
                        .map_or(0.0, |(tx, ty)| f32::from(text.coverage[ty * text.w as usize + tx]) / 255.0);
                    in_icon.max(in_text)
                };
                // Bottom to top: shadow, body, hairline, icon and text.
                let mut p = (0.0, shade);
                p = over((0.075, 0.94), body, p);
                p = over((1.0, 0.20), line, p);
                p = over((0.93, 1.0), ink * body, p);
                out[y * self.w as usize + x] = pack(p.0, p.1, x, y);
            }
        }
    }
}

/// A grey with an opacity, laid over the premultiplied `(grey, alpha)` below it.
fn over((grey, alpha): (f32, f32), coverage: f32, below: (f32, f32)) -> (f32, f32) {
    let a = alpha * coverage;
    (grey * a + below.0 * (1.0 - a), a + below.1 * (1.0 - a))
}

/// Signed distance to a rounded rectangle around the origin.
fn rounded(x: f32, y: f32, half_w: f32, half_h: f32, r: f32) -> f32 {
    let qx = x.abs() - half_w + r;
    let qy = y.abs() - half_h + r;
    (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt() + qx.max(qy).min(0.0) - r
}

/// Coverage of an icon at a point relative to its centre, in logical units on a 16-unit square.
fn icon_ink(icon: CueIcon, x: f32, y: f32, scale: f32) -> f32 {
    if x.abs() > 9.0 || y.abs() > 9.0 {
        return 0.0;
    }
    const PEN: f32 = 0.75;
    let cover = |d: f32| (0.5 - d * scale).clamp(0.0, 1.0);
    match icon {
        CueIcon::Refused => {
            let r = (x * x + y * y).sqrt();
            let ring = (r - 6.2).abs() - PEN;
            let slash = ((x - y) * std::f32::consts::FRAC_1_SQRT_2).abs() - PEN;
            cover(ring).max(if r < 6.2 { cover(slash) } else { 0.0 })
        }
        CueIcon::Pinned | CueIcon::Free => {
            // A padlock; open, its bow is lifted on the right side.
            let body = rounded(x, y - 2.9, 5.2, 3.9, 1.5);
            let rise = if icon == CueIcon::Free { 1.5 } else { 0.0 };
            let (bx, by) = (x, y + 2.9 + rise);
            let bow = if by < 0.0 {
                ((bx * bx + by * by).sqrt() - 3.1).abs() - PEN
            } else {
                let leg = if icon == CueIcon::Free && bx > 0.0 { (bx - 3.1).hypot((by - 0.4).max(0.0)) } else { (bx.abs() - 3.1).abs() };
                leg - PEN
            };
            cover(body).max(if y < -0.6 { cover(bow) } else { 0.0 })
        }
    }
}

/// Between two entries of a table. `at` must be below its last index.
fn sample(line: &[(f32, f32)], at: f32) -> (f32, f32) {
    let i = at as usize;
    let (a, b, t) = (line[i], line[i + 1], at - i as f32);
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

/// `1` in the middle, `0` from a distance of one, with soft ends.
fn bell(t: f32) -> f32 {
    let left = (1.0 - t * t).max(0.0);
    left * left
}

fn smooth(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// White light of opacity `light` over a dark halo of opacity `dark`.
fn glow(light: f32, dark: f32, x: usize, y: usize) -> u32 {
    let light = light.clamp(0.0, 1.0);
    pack(light, light + dark.clamp(0.0, 1.0) * (1.0 - light), x, y)
}

/// Premultiplied grey. A fixed dither of less than one step hides the bands that eight bits
/// would leave in a long soft gradient.
fn pack(grey: f32, alpha: f32, x: usize, y: usize) -> u32 {
    if alpha <= 0.0005 {
        return 0;
    }
    const ORDER: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    let dither = (f32::from(ORDER[(y % 4) * 4 + x % 4]) + 0.5) / 16.0;
    let a = (alpha.min(1.0) * 255.0 + dither) as u32;
    let a = a.min(255);
    let g = ((grey.min(1.0) * 255.0 + dither) as u32).min(a);
    (a << 24) | (g << 16) | (g << 8) | g
}

#[cfg(test)]
pub(super) mod tests;
