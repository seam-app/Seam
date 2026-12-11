use std::collections::{HashMap, HashSet, VecDeque};

use seam_proto::{DisplayInfo, HostId, HostInfo, Layout, Placement, SpaceOptions};
use serde::{Deserialize, Serialize};
use thiserror::Error;

mod topology;
pub use topology::{connect_layout, layout_is_reachable};

/// Default corner dead-zone in logical units (prevents accidental edge crossings near corners).
pub const DEFAULT_CORNER_DEADZONE: f64 = 4.0;

/// Default magnetic snap distance in logical units when dragging displays in the layout editor.
pub const DEFAULT_SNAP_DISTANCE: i32 = 12;

/// Target shared-edge length for a newly snapped display (clamped to the shorter edge).
pub const MIN_HOST_EDGE_OVERLAP: u32 = 100;

/// Maximum number of placements allowed in a single [`Layout`] (caps O(n^2) validation cost).
pub const MAX_LAYOUT_PLACEMENTS: usize = 256;

/// Maximum single display width/height in logical units accepted in a layout.
pub const MAX_DISPLAY_DIM: u32 = 32_768;

/// Maximum absolute global canvas coordinate (`gx`, `gy`) accepted in a layout.
pub const MAX_CANVAS_COORD: i32 = 1_000_000;

/// Floating-point tolerance when testing whether a post-move local cursor sits on a display edge.
const EDGE_EPSILON: f64 = 1e-6;

/// A 2D point in logical units (`+x` right, `+y` down).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    #[inline]
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// An integer axis-aligned rectangle on the global canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rect {
    pub gx: i32,
    pub gy: i32,
    pub w: u32,
    pub h: u32,
}

impl Rect {
    #[inline]
    pub fn left(&self) -> i64 {
        i64::from(self.gx)
    }

    #[inline]
    pub fn right(&self) -> i64 {
        i64::from(self.gx) + i64::from(self.w)
    }

    #[inline]
    pub fn top(&self) -> i64 {
        i64::from(self.gy)
    }

    #[inline]
    pub fn bottom(&self) -> i64 {
        i64::from(self.gy) + i64::from(self.h)
    }
}

/// Unique identifier for one display on one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DisplayRef {
    pub host: HostId,
    pub display_id: u32,
}

impl DisplayRef {
    #[inline]
    pub const fn new(host: HostId, display_id: u32) -> Self {
        Self { host, display_id }
    }
}

/// Side of a display that the cursor is leaving across.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Resolved destination on another host when crossing a display edge.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub host: HostId,
    pub display_id: u32,
    /// Display-local X coordinate in logical units `[0.0, target.w - 1]`.
    pub x: f64,
    /// Display-local Y coordinate in logical units `[0.0, target.h - 1]`.
    pub y: f64,
}

/// Hard layout validation error (layout must be rejected).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LayoutError {
    #[error("layout has {count} placements, exceeding limit of {max}")]
    TooManyPlacements { count: usize, max: usize },

    #[error("display ({host}, {display_id}) has zero width or height")]
    ZeroSizedDisplay { host: HostId, display_id: u32 },

    #[error("display ({host}, {display_id}) dimensions or canvas coordinates are out of range")]
    OutOfRange { host: HostId, display_id: u32 },

    #[error("duplicate placement for display ({host}, {display_id})")]
    DuplicateDisplay { host: HostId, display_id: u32 },

    #[error("displays ({}, {}) and ({}, {}) overlap", a.host, a.display_id, b.host, b.display_id)]
    Overlap { a: DisplayRef, b: DisplayRef },

    #[error("host {host} has displays that do not touch each other (OS requires connected displays)")]
    DisconnectedHostDisplays { host: HostId },
}

/// Non-fatal layout validation warning (layout is still allowed).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LayoutWarning {
    #[error("display ({host}, {display_id}) does not share an edge with any other display")]
    IsolatedDisplay { host: HostId, display_id: u32 },

    #[error("layout is split into {components} disconnected groups of displays")]
    DisconnectedGraph { components: usize },
}

/// Combined errors and warnings from [`validate_layout`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationReport {
    pub errors: Vec<LayoutError>,
    pub warnings: Vec<LayoutWarning>,
}

impl ValidationReport {
    /// Returns `true` if there are no hard errors (warnings are still permitted).
    pub fn is_valid(&self) -> bool {
        self.errors.is_empty()
    }
}

/// Return `true` if `incoming` supersedes `current` according to the Seam layout merge rule:
/// higher `version` wins; on equal `version`, higher `updated_by` [`HostId`] wins.
#[inline]
pub fn layout_precedes(incoming: &Layout, current: &Layout) -> bool {
    (incoming.version, incoming.updated_by) > (current.version, current.updated_by)
}

/// Deterministic layout conflict resolution: returns whichever layout wins under
/// [`layout_precedes`] (if both have identical `(version, updated_by)`, keeps `current`).
#[inline]
pub fn merge_layout<'a>(current: &'a Layout, incoming: &'a Layout) -> &'a Layout {
    if layout_precedes(incoming, current) {
        incoming
    } else {
        current
    }
}

/// Return `true` if `incoming` supersedes `current` according to the replicated Space options
/// last-writer-wins merge rule: higher `version` wins; equal `version` breaks ties by higher
/// `updated_by` [`HostId`].
#[inline]
pub fn space_options_precedes(incoming: &SpaceOptions, current: &SpaceOptions) -> bool {
    (incoming.version, incoming.updated_by) > (current.version, current.updated_by)
}

/// Deterministic Space options conflict resolution: returns whichever wins under
/// [`space_options_precedes`] (if identical, keeps `current`).
#[inline]
pub fn merge_space_options<'a>(
    current: &'a SpaceOptions,
    incoming: &'a SpaceOptions,
) -> &'a SpaceOptions {
    if space_options_precedes(incoming, current) {
        incoming
    } else {
        current
    }
}

/// Construct the default auto-layout: hosts arranged side by side left-to-right, preserving
/// each host's internal `(local_x, local_y)` display arrangement and ensuring adjacent hosts
/// share a positive-length vertical boundary.
///
/// Hosts are laid out in the slice order provided (callers wanting identical auto-layouts
/// computed independently on different peers should sort `hosts` by `HostInfo::id` first).
pub fn auto_layout(hosts: &[HostInfo], updated_by: HostId) -> Layout {
    let mut placements = Vec::new();
    let mut prev_right_x: Option<i64> = None;
    let mut prev_right_y: i64 = 0;

    for host in hosts {
        let valid_displays: Vec<&DisplayInfo> = host
            .displays
            .iter()
            .filter(|d| d.width > 0 && d.height > 0)
            .collect();
        if valid_displays.is_empty() {
            continue;
        }

        let min_x = valid_displays
            .iter()
            .map(|d| i64::from(d.local_x))
            .min()
            .unwrap();
        let min_y = valid_displays
            .iter()
            .map(|d| i64::from(d.local_y))
            .min()
            .unwrap();

        let (offset_x, offset_y) = match prev_right_x {
            None => (-min_x, -min_y),
            Some(right_x) => {
                // Align this host's leftmost display top with the previous host's rightmost
                // display top so the two hosts always share a positive-length vertical edge.
                let leftmost_y = valid_displays
                    .iter()
                    .filter(|d| i64::from(d.local_x) == min_x)
                    .map(|d| i64::from(d.local_y))
                    .min()
                    .unwrap_or(min_y);
                (right_x - min_x, prev_right_y - leftmost_y)
            }
        };

        let mut host_max_right = i64::MIN;
        let mut host_rightmost_top = 0i64;
        for d in valid_displays {
            let gx = (i64::from(d.local_x) + offset_x)
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let gy = (i64::from(d.local_y) + offset_y)
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            let p = Placement {
                host: host.id,
                display_id: d.id,
                gx,
                gy,
                w: d.width,
                h: d.height,
            };
            let right = p.right();
            if right > host_max_right || (right == host_max_right && p.top() < host_rightmost_top) {
                host_max_right = right;
                host_rightmost_top = p.top();
            }
            placements.push(p);
        }

        prev_right_x = Some(host_max_right);
        prev_right_y = host_rightmost_top;
    }

    Layout::new(1, updated_by, placements)
}

/// Update `layout` in place to reflect a host's current [`HostInfo::displays`], keeping the
/// host's internal OS arrangement intact and preserving its canvas anchor when possible.
///
/// If the updated displays would overlap another host (or if the host was not yet present in
/// `layout`), the host is placed flush to the right of all other hosts.
pub fn sync_host_displays(layout: &mut Layout, host: &HostInfo) {
    let valid_displays: Vec<&DisplayInfo> = host
        .displays
        .iter()
        .filter(|d| d.width > 0 && d.height > 0)
        .collect();

    // Find an existing anchor offset before removing old placements for this host.
    // Prefer the primary display so rearranging a secondary monitor keeps the host group anchored
    // at its current global canvas offset.
    let existing_offset: Option<(i64, i64)> = valid_displays
        .iter()
        .find(|d| d.primary)
        .and_then(|d| {
            layout
                .placements
                .iter()
                .find(|p| p.host == host.id && p.display_id == d.id)
                .map(|old| {
                    (
                        i64::from(old.gx) - i64::from(d.local_x),
                        i64::from(old.gy) - i64::from(d.local_y),
                    )
                })
        })
        .or_else(|| {
            layout
                .placements
                .iter()
                .filter(|p| p.host == host.id)
                .find_map(|old| {
                    valid_displays
                        .iter()
                        .find(|d| d.id == old.display_id)
                        .map(|d| {
                            (
                                i64::from(old.gx) - i64::from(d.local_x),
                                i64::from(old.gy) - i64::from(d.local_y),
                            )
                        })
                })
        })
        .or_else(|| {
            // Fall back to keeping the host's previous bounding-box top-left.
            let old_min_x = layout
                .placements
                .iter()
                .filter(|p| p.host == host.id)
                .map(Placement::left)
                .min()?;
            let old_min_y = layout
                .placements
                .iter()
                .filter(|p| p.host == host.id)
                .map(Placement::top)
                .min()?;
            let new_min_x = valid_displays.iter().map(|d| i64::from(d.local_x)).min()?;
            let new_min_y = valid_displays.iter().map(|d| i64::from(d.local_y)).min()?;
            Some((old_min_x - new_min_x, old_min_y - new_min_y))
        });

    layout.placements.retain(|p| p.host != host.id);
    if valid_displays.is_empty() {
        return;
    }

    let build_with_offset = |ox: i64, oy: i64| -> Vec<Placement> {
        valid_displays
            .iter()
            .map(|d| Placement {
                host: host.id,
                display_id: d.id,
                gx: (i64::from(d.local_x) + ox).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                    as i32,
                gy: (i64::from(d.local_y) + oy).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
                    as i32,
                w: d.width,
                h: d.height,
            })
            .collect()
    };

    if let Some((ox, oy)) = existing_offset {
        let candidate = build_with_offset(ox, oy);
        let overlaps_other = candidate.iter().any(|c| {
            layout
                .placements
                .iter()
                .any(|o| rects_overlap_i64(p_rect(c), p_rect(o)))
        });
        if !overlaps_other {
            layout.placements.extend(candidate);
            return;
        }
    }

    // Place flush to the right of all remaining placements (or at origin if empty).
    let min_x = valid_displays
        .iter()
        .map(|d| i64::from(d.local_x))
        .min()
        .unwrap();
    let min_y = valid_displays
        .iter()
        .map(|d| i64::from(d.local_y))
        .min()
        .unwrap();

    let (ox, oy) = if let Some(rightmost) = layout.placements.iter().max_by(|a, b| {
        a.right()
            .cmp(&b.right())
            .then_with(|| b.top().cmp(&a.top()))
    }) {
        let leftmost_y = valid_displays
            .iter()
            .filter(|d| i64::from(d.local_x) == min_x)
            .map(|d| i64::from(d.local_y))
            .min()
            .unwrap_or(min_y);
        (rightmost.right() - min_x, rightmost.top() - leftmost_y)
    } else {
        (-min_x, -min_y)
    };

    layout.placements.extend(build_with_offset(ox, oy));
}

/// Shift every display belonging to `host` by `(delta_gx, delta_gy)`, keeping the host's
/// internal display arrangement intact.
pub fn move_host(layout: &Layout, host: HostId, delta_gx: i32, delta_gy: i32) -> Layout {
    let mut updated = layout.clone();
    for p in &mut updated.placements {
        if p.host == host {
            p.gx = p.gx.saturating_add(delta_gx);
            p.gy = p.gy.saturating_add(delta_gy);
        }
    }
    updated
}

/// Move `display_id` of `host` to `(new_gx, new_gy)` and translate all sibling displays of
/// `host` by the same delta so the host's OS display arrangement stays rigid.
///
/// Returns `None` if `(host, display_id)` is not present in `layout`.
pub fn move_display_group(
    layout: &Layout,
    host: HostId,
    display_id: u32,
    new_gx: i32,
    new_gy: i32,
) -> Option<Layout> {
    let anchor = layout
        .placements
        .iter()
        .find(|p| p.host == host && p.display_id == display_id)?;
    let dx = new_gx.saturating_sub(anchor.gx);
    let dy = new_gy.saturating_sub(anchor.gy);
    Some(move_host(layout, host, dx, dy))
}

/// Move `display_id` of `host` to `(new_gx, new_gy)`, respecting `layout.is_host_locked(host)`.
///
/// - When `host` is locked (`lockArrangement == true`), moves all displays of `host` together
///   as one rigid block (identical to [`move_display_group`]).
/// - When `host` is unlocked (`lockArrangement == false`), moves ONLY `(host, display_id)` in
///   Space coordinates.
///
/// Returns `None` if `(host, display_id)` is not present in `layout`.
pub fn move_display(
    layout: &Layout,
    host: HostId,
    display_id: u32,
    new_gx: i32,
    new_gy: i32,
) -> Option<Layout> {
    if layout.is_host_locked(host) {
        return move_display_group(layout, host, display_id, new_gx, new_gy);
    }
    let mut updated = layout.clone();
    let target = updated
        .placements
        .iter_mut()
        .find(|p| p.host == host && p.display_id == display_id)?;
    target.gx = new_gx;
    target.gy = new_gy;
    Some(updated)
}

/// Migrate a v0.2 layout (per-host rigid placements, no `host_locks`) to a v0.3 per-display
/// layout.
///
/// - Every host in `hosts` without an explicit `host_locks` entry defaults to `true` (locked)
///   for safety on existing setups.
/// - Any host whose placements in `layout` are missing displays, contain a legacy single-block
///   placeholder (`display_id == 0` or mismatched count/dimensions), or are absent is expanded
///   to per-display placements using its current OS-relative `(local_x, local_y)` offsets while
///   preserving its canvas anchor when non-overlapping.
pub fn migrate_v2_layout(layout: &Layout, hosts: &[HostInfo]) -> Layout {
    let mut migrated = layout.clone();
    for host in hosts {
        migrated.host_locks.entry(host.id).or_insert(true);
        // An offline host may have no cached inventory yet. Keep its anchor until it reports.
        if !host.displays.is_empty() && !host_display_set_matches(&migrated, host) {
            sync_host_displays(&mut migrated, host);
        }
    }
    migrated
}

/// Returns `true` if `layout` contains exact placements (matching `display_id`, `width`, `height`)
/// for every valid display of `host` (ignoring relative positions).
pub fn host_display_set_matches(layout: &Layout, host: &HostInfo) -> bool {
    let valid_displays: Vec<&DisplayInfo> = host
        .displays
        .iter()
        .filter(|d| d.width > 0 && d.height > 0)
        .collect();
    let existing: Vec<&Placement> = layout
        .placements
        .iter()
        .filter(|p| p.host == host.id)
        .collect();
    if existing.len() != valid_displays.len() {
        return false;
    }
    valid_displays.iter().all(|d| {
        existing
            .iter()
            .any(|p| p.display_id == d.id && p.w == d.width && p.h == d.height)
    })
}

/// Returns `true` if `layout`'s placements for `host` match `host.displays` in IDs, dimensions,
/// AND internal OS-relative `(local_x, local_y)` offsets.
pub fn host_relative_arrangement_matches(layout: &Layout, host: &HostInfo) -> bool {
    let valid_displays: Vec<&DisplayInfo> = host
        .displays
        .iter()
        .filter(|d| d.width > 0 && d.height > 0)
        .collect();
    let existing: Vec<&Placement> = layout
        .placements
        .iter()
        .filter(|p| p.host == host.id)
        .collect();
    if existing.len() != valid_displays.len() {
        return false;
    }
    let mut expected_offset: Option<(i64, i64)> = None;
    for d in valid_displays {
        let Some(p) = existing
            .iter()
            .find(|p| p.display_id == d.id && p.w == d.width && p.h == d.height)
        else {
            return false;
        };
        let offset = (
            i64::from(p.gx) - i64::from(d.local_x),
            i64::from(p.gy) - i64::from(d.local_y),
        );
        match expected_offset {
            None => expected_offset = Some(offset),
            Some(exp) if exp != offset => return false,
            Some(_) => {}
        }
    }
    true
}

/// Extract desired `(display_id, local_x, local_y)` positions for `host` from `layout`,
/// normalized so `host`'s primary display sits at `(0, 0)`.
///
/// Returns `None` if `layout` does not contain matching placements for all valid displays of `host`.
pub fn host_relative_positions(layout: &Layout, host: &HostInfo) -> Option<Vec<(u32, i32, i32)>> {
    if !host_display_set_matches(layout, host) {
        return None;
    }
    let valid_displays: Vec<&DisplayInfo> = host
        .displays
        .iter()
        .filter(|d| d.width > 0 && d.height > 0)
        .collect();
    if valid_displays.is_empty() {
        return Some(Vec::new());
    }
    let primary_id = valid_displays
        .iter()
        .find(|d| d.primary)
        .unwrap_or(&valid_displays[0])
        .id;
    let primary_p = layout
        .placements
        .iter()
        .find(|p| p.host == host.id && p.display_id == primary_id)?;

    let ox = i64::from(primary_p.gx);
    let oy = i64::from(primary_p.gy);
    let mut out = Vec::with_capacity(valid_displays.len());
    for d in valid_displays {
        let p = layout
            .placements
            .iter()
            .find(|p| p.host == host.id && p.display_id == d.id)?;
        let rx = (i64::from(p.gx) - ox).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let ry = (i64::from(p.gy) - oy).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        out.push((d.id, rx, ry));
    }
    Some(out)
}

/// Compute the bounding box enclosing all displays belonging to `host`, if any.
pub fn host_bounds(layout: &Layout, host: HostId) -> Option<Rect> {
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    let mut any = false;

    for p in layout.placements.iter().filter(|p| p.host == host) {
        any = true;
        min_x = min_x.min(p.left());
        min_y = min_y.min(p.top());
        max_x = max_x.max(p.right());
        max_y = max_y.max(p.bottom());
    }

    if !any {
        return None;
    }

    Some(Rect {
        gx: min_x.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        gy: min_y.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        w: (max_x - min_x).clamp(0, i64::from(u32::MAX)) as u32,
        h: (max_y - min_y).clamp(0, i64::from(u32::MAX)) as u32,
    })
}

/// Map a point `(x, y)` in a host's desktop logical coordinate space (as reported by
/// `seam_platform::CapturedEvent::Move`) to `(display_id, display_local_x, display_local_y)`.
///
/// If `(x, y)` lies strictly inside a display `[local_x, local_x + width) x [local_y, local_y + height)`,
/// that display is returned. If `(x, y)` falls on an outer boundary or slightly outside due to OS
/// clamping, the nearest display is selected and the local coordinate is clamped into
/// `[0.0, width - 1] x [0.0, height - 1]`.
pub fn find_display_at_host_point(
    displays: &[DisplayInfo],
    x: f64,
    y: f64,
) -> Option<(u32, f64, f64)> {
    // 1. Exact half-open containment check first.
    for d in displays {
        if d.width == 0 || d.height == 0 {
            continue;
        }
        let lx = x - f64::from(d.local_x);
        let ly = y - f64::from(d.local_y);
        if lx >= 0.0 && lx < f64::from(d.width) && ly >= 0.0 && ly < f64::from(d.height) {
            return Some((d.id, lx, ly));
        }
    }

    // 2. Fall back to nearest display (e.g., cursor clamped to right/bottom boundary).
    let mut best: Option<(f64, u32, f64, f64)> = None;
    for d in displays {
        if d.width == 0 || d.height == 0 {
            continue;
        }
        let max_x = (f64::from(d.width) - 1.0).max(0.0);
        let max_y = (f64::from(d.height) - 1.0).max(0.0);
        let cx = (x - f64::from(d.local_x)).clamp(0.0, max_x);
        let cy = (y - f64::from(d.local_y)).clamp(0.0, max_y);
        let dx = (f64::from(d.local_x) + cx) - x;
        let dy = (f64::from(d.local_y) + cy) - y;
        let dist2 = dx * dx + dy * dy;
        if best.is_none_or(|(b_dist2, _, _, _)| dist2 < b_dist2) {
            best = Some((dist2, d.id, cx, cy));
        }
    }

    best.map(|(_, id, cx, cy)| (id, cx, cy))
}

/// Validate a layout for hard errors (zero-sized displays, duplicate displays, overlapping
/// placements) and non-fatal warnings (isolated displays, disconnected layout graph).
pub fn validate_layout(layout: &Layout) -> ValidationReport {
    let mut report = ValidationReport::default();
    let placements = &layout.placements;

    if placements.len() > MAX_LAYOUT_PLACEMENTS {
        report.errors.push(LayoutError::TooManyPlacements {
            count: placements.len(),
            max: MAX_LAYOUT_PLACEMENTS,
        });
        return report;
    }

    let mut seen: HashSet<DisplayRef> = HashSet::with_capacity(placements.len());
    for p in placements {
        if p.w == 0 || p.h == 0 {
            report.errors.push(LayoutError::ZeroSizedDisplay {
                host: p.host,
                display_id: p.display_id,
            });
        }
        if p.w > MAX_DISPLAY_DIM
            || p.h > MAX_DISPLAY_DIM
            || i64::from(p.gx).abs() > i64::from(MAX_CANVAS_COORD)
            || i64::from(p.gy).abs() > i64::from(MAX_CANVAS_COORD)
        {
            report.errors.push(LayoutError::OutOfRange {
                host: p.host,
                display_id: p.display_id,
            });
        }
        let key = DisplayRef::new(p.host, p.display_id);
        if !seen.insert(key) {
            report.errors.push(LayoutError::DuplicateDisplay {
                host: p.host,
                display_id: p.display_id,
            });
        }
    }

    let n = placements.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];

    for i in 0..n {
        let a = &placements[i];
        let ra = p_rect(a);
        for j in (i + 1)..n {
            let b = &placements[j];
            let rb = p_rect(b);
            if rects_overlap_i64(ra, rb) {
                report.errors.push(LayoutError::Overlap {
                    a: DisplayRef::new(a.host, a.display_id),
                    b: DisplayRef::new(b.host, b.display_id),
                });
            } else if rects_share_edge_i64(ra, rb) {
                adj[i].push(j);
                adj[j].push(i);
            }
        }
    }

    // Even a short shared edge connects two displays in an existing OS arrangement.
    let mut host_indices: HashMap<HostId, Vec<usize>> = HashMap::new();
    for (i, p) in placements.iter().enumerate() {
        host_indices.entry(p.host).or_default().push(i);
    }
    let mut disconnected_hosts: Vec<HostId> = Vec::new();
    for (&host_id, indices) in &host_indices {
        if indices.len() <= 1 {
            continue;
        }
        let mut visited = vec![false; indices.len()];
        let mut queue = VecDeque::new();
        visited[0] = true;
        queue.push_back(0usize);
        let mut reached = 1usize;
        while let Some(u) = queue.pop_front() {
            let ru = p_rect(&placements[indices[u]]);
            for v in 0..indices.len() {
                if visited[v] {
                    continue;
                }
                let rv = p_rect(&placements[indices[v]]);
                if rects_share_edge_i64(ru, rv) {
                    visited[v] = true;
                    reached += 1;
                    queue.push_back(v);
                }
            }
        }
        if reached < indices.len() {
            disconnected_hosts.push(host_id);
        }
    }
    disconnected_hosts.sort();
    for host in disconnected_hosts {
        report
            .errors
            .push(LayoutError::DisconnectedHostDisplays { host });
    }

    if n > 1 {
        for (i, p) in placements.iter().enumerate() {
            if adj[i].is_empty() {
                report.warnings.push(LayoutWarning::IsolatedDisplay {
                    host: p.host,
                    display_id: p.display_id,
                });
            }
        }

        // Count connected components across the edge-adjacency graph.
        let mut visited = vec![false; n];
        let mut components = 0usize;
        let mut queue = VecDeque::new();
        for start in 0..n {
            if visited[start] {
                continue;
            }
            components += 1;
            visited[start] = true;
            queue.push_back(start);
            while let Some(u) = queue.pop_front() {
                for &v in &adj[u] {
                    if !visited[v] {
                        visited[v] = true;
                        queue.push_back(v);
                    }
                }
            }
        }
        if components > 1 {
            report
                .warnings
                .push(LayoutWarning::DisconnectedGraph { components });
        }
    }

    report
}

/// Snap a dragged display (moving its entire host group rigidly) to neighboring hosts' edges
/// within [`DEFAULT_SNAP_DISTANCE`] (12 logical units).
///
/// Returns the snapped `(gx, gy)` for `moving`.
pub fn snap(layout: &Layout, moving: DisplayRef, proposed: (i32, i32)) -> (i32, i32) {
    snap_with_threshold(layout, moving, proposed, DEFAULT_SNAP_DISTANCE)
}

/// Snap a dragged display (moving its entire host group rigidly) to neighboring hosts' edges
/// within `threshold` logical units.
///
/// Snapping never pulls the moving host group into an overlap with another host, and prefers
/// positions that share a positive-length edge with a neighbor over corner-only contact.
pub fn snap_with_threshold(
    layout: &Layout,
    moving: DisplayRef,
    proposed: (i32, i32),
    threshold: i32,
) -> (i32, i32) {
    if threshold <= 0 {
        return proposed;
    }

    let Some(anchor) = layout
        .placements
        .iter()
        .find(|p| p.host == moving.host && p.display_id == moving.display_id)
    else {
        return proposed;
    };

    let dx = i64::from(proposed.0) - i64::from(anchor.gx);
    let dy = i64::from(proposed.1) - i64::from(anchor.gy);

    let moving_rects: Vec<RectI64> = layout
        .placements
        .iter()
        .filter(|p| p.host == moving.host)
        .map(|p| RectI64 {
            left: p.left() + dx,
            right: p.right() + dx,
            top: p.top() + dy,
            bottom: p.bottom() + dy,
        })
        .collect();

    let other_rects: Vec<RectI64> = layout
        .placements
        .iter()
        .filter(|p| p.host != moving.host)
        .map(p_rect)
        .collect();

    if other_rects.is_empty() {
        return proposed;
    }

    let thresh = i64::from(threshold);
    let mut x_candidates = vec![0i64];
    let mut y_candidates = vec![0i64];

    for m in &moving_rects {
        for o in &other_rects {
            let v_near = m.top <= o.bottom + thresh && o.top <= m.bottom + thresh;
            let h_near = m.left <= o.right + thresh && o.left <= m.right + thresh;

            if v_near {
                for cand in [
                    o.right - m.left,
                    o.left - m.right,
                    o.left - m.left,
                    o.right - m.right,
                ] {
                    if cand.abs() <= thresh && !x_candidates.contains(&cand) {
                        x_candidates.push(cand);
                    }
                }
            }

            if h_near {
                for cand in [
                    o.bottom - m.top,
                    o.top - m.bottom,
                    o.top - m.top,
                    o.bottom - m.bottom,
                ] {
                    if cand.abs() <= thresh && !y_candidates.contains(&cand) {
                        y_candidates.push(cand);
                    }
                }
            }
        }
    }

    // Score candidate offsets `(ax, ay)`. Only consider non-overlapping placements.
    // Ranking (higher is better):
    // 1. Shares a positive-length edge with at least one other host (true > false).
    // 2. Number of snapped axes (2 > 1 > 0).
    // 3. Smaller Manhattan snap displacement `|ax| + |ay|`.
    // 4. Deterministic tie-breaker on `(ax.abs(), ax, ay)`.
    type SnapScore = (bool, u8, i64, i64, i64, i64);
    let mut best: Option<(SnapScore, i64, i64)> = None;

    for &ax in &x_candidates {
        for &ay in &y_candidates {
            let mut overlaps = false;
            let mut touches_edge = false;

            'check: for m in &moving_rects {
                let shifted = RectI64 {
                    left: m.left + ax,
                    right: m.right + ax,
                    top: m.top + ay,
                    bottom: m.bottom + ay,
                };
                for o in &other_rects {
                    if rects_overlap_i64(shifted, *o) {
                        overlaps = true;
                        break 'check;
                    }
                    if rects_share_edge_i64(shifted, *o) {
                        touches_edge = true;
                    }
                }
            }

            if overlaps {
                continue;
            }

            let snapped_axes = u8::from(ax != 0) + u8::from(ay != 0);
            let dist = ax.abs() + ay.abs();
            let score = (touches_edge, snapped_axes, -dist, -ax.abs(), -ax, -ay);

            if best.is_none_or(|(best_score, _, _)| score > best_score) {
                best = Some((score, ax, ay));
            }
        }
    }

    match best {
        Some((_, ax, ay)) => (
            (i64::from(proposed.0) + ax) as i32,
            (i64::from(proposed.1) + ay) as i32,
        ),
        None => proposed,
    }
}

/// Snap a dragged display to neighboring edges within [`DEFAULT_SNAP_DISTANCE`] (12 logical units),
/// respecting `layout.is_host_locked(moving.host)`:
/// - If locked, snaps the entire host group rigidly (same as [`snap`]).
/// - If unlocked, snaps ONLY `moving` against all other displays (both same-host siblings and
///   other hosts' displays) without overlapping any display.
pub fn snap_display(layout: &Layout, moving: DisplayRef, proposed: (i32, i32)) -> (i32, i32) {
    snap_display_with_threshold(layout, moving, proposed, DEFAULT_SNAP_DISTANCE)
}

/// Same as [`snap_display`], with an explicit snap `threshold` in logical units.
pub fn snap_display_with_threshold(
    layout: &Layout,
    moving: DisplayRef,
    proposed: (i32, i32),
    threshold: i32,
) -> (i32, i32) {
    if layout.is_host_locked(moving.host) {
        return snap_with_threshold(layout, moving, proposed, threshold);
    }
    if threshold <= 0 {
        return proposed;
    }

    let Some(anchor) = layout
        .placements
        .iter()
        .find(|p| p.host == moving.host && p.display_id == moving.display_id)
    else {
        return proposed;
    };

    let m = RectI64 {
        left: i64::from(proposed.0),
        right: i64::from(proposed.0) + i64::from(anchor.w),
        top: i64::from(proposed.1),
        bottom: i64::from(proposed.1) + i64::from(anchor.h),
    };

    let other_rects: Vec<RectI64> = layout
        .placements
        .iter()
        .filter(|p| !(p.host == moving.host && p.display_id == moving.display_id))
        .map(p_rect)
        .collect();

    if other_rects.is_empty() {
        return proposed;
    }

    let thresh = i64::from(threshold);
    let mut x_candidates = vec![0i64];
    let mut y_candidates = vec![0i64];

    for o in &other_rects {
        let v_near = m.top <= o.bottom + thresh && o.top <= m.bottom + thresh;
        let h_near = m.left <= o.right + thresh && o.left <= m.right + thresh;

        if v_near {
            for cand in [
                o.right - m.left,
                o.left - m.right,
                o.left - m.left,
                o.right - m.right,
            ] {
                if cand.abs() <= thresh && !x_candidates.contains(&cand) {
                    x_candidates.push(cand);
                }
            }
        }

        if h_near {
            for cand in [
                o.bottom - m.top,
                o.top - m.bottom,
                o.top - m.top,
                o.bottom - m.bottom,
            ] {
                if cand.abs() <= thresh && !y_candidates.contains(&cand) {
                    y_candidates.push(cand);
                }
            }
        }
    }

    type SnapScore = (bool, u8, i64, i64, i64, i64);
    let mut best: Option<(SnapScore, i64, i64)> = None;

    for &ax in &x_candidates {
        for &ay in &y_candidates {
            let shifted = RectI64 {
                left: m.left + ax,
                right: m.right + ax,
                top: m.top + ay,
                bottom: m.bottom + ay,
            };
            let mut overlaps = false;
            let mut touches_edge = false;
            for o in &other_rects {
                if rects_overlap_i64(shifted, *o) {
                    overlaps = true;
                    break;
                }
                if rects_share_edge_i64(shifted, *o) {
                    touches_edge = true;
                }
            }
            if overlaps {
                continue;
            }
            let snapped_axes = u8::from(ax != 0) + u8::from(ay != 0);
            let dist = ax.abs() + ay.abs();
            let score = (touches_edge, snapped_axes, -dist, -ax.abs(), -ax, -ay);
            if best.is_none_or(|(best_score, _, _)| score > best_score) {
                best = Some((score, ax, ay));
            }
        }
    }

    match best {
        Some((_, ax, ay)) => (
            (i64::from(proposed.0) + ax) as i32,
            (i64::from(proposed.1) + ay) as i32,
        ),
        None => proposed,
    }
}

/// Returns `true` if `host`'s displays in `layout` have no internal overlaps and form a single
/// connected component under edge-adjacency with positive overlap.
pub fn is_host_arrangement_valid(layout: &Layout, host: HostId) -> bool {
    let rects: Vec<RectI64> = layout
        .placements
        .iter()
        .filter(|p| p.host == host)
        .map(p_rect)
        .collect();
    if rects.len() <= 1 {
        return true;
    }
    for i in 0..rects.len() {
        for j in (i + 1)..rects.len() {
            if rects_overlap_i64(rects[i], rects[j]) {
                return false;
            }
        }
    }
    let mut visited = vec![false; rects.len()];
    let mut queue = VecDeque::new();
    visited[0] = true;
    queue.push_back(0usize);
    let mut reached = 1usize;
    while let Some(u) = queue.pop_front() {
        for v in 0..rects.len() {
            if !visited[v] && rects_share_edge_i64(rects[u], rects[v]) {
                visited[v] = true;
                reached += 1;
                queue.push_back(v);
            }
        }
    }
    reached == rects.len()
}

/// Snap disconnected unlocked hosts before Apply. Other validation errors keep the draft intact.
pub fn snap_disconnected_hosts(mut layout: Layout) -> Layout {
    let report = validate_layout(&layout);
    if report.errors.iter().any(|err| !matches!(err, LayoutError::DisconnectedHostDisplays { .. })) {
        return layout;
    }
    for err in report.errors {
        if let LayoutError::DisconnectedHostDisplays { host } = err {
            layout = snap_host_displays(&layout, host);
        }
    }
    layout
}

/// Snap all displays belonging to `host` to the nearest valid arrangement where every display of
/// `host` touches another display of `host` along a shared edge (overlap >= [`MIN_HOST_EDGE_OVERLAP`])
/// with no internal overlaps, avoiding overlaps with other hosts' displays whenever possible.
///
/// Used by Apply and exposed for the UI so disconnected displays of a single host snap cleanly
/// into an OS-valid arrangement.
pub fn snap_host_displays(layout: &Layout, host: HostId) -> Layout {
    if layout.is_host_locked(host) || layout.placements.len() > MAX_LAYOUT_PLACEMENTS {
        return layout.clone();
    }
    let host_indices: Vec<usize> = layout
        .placements
        .iter()
        .enumerate()
        .filter_map(|(i, p)| (p.host == host).then_some(i))
        .collect();
    if host_indices.len() <= 1 {
        return layout.clone();
    }

    let other_rects: Vec<RectI64> = layout
        .placements
        .iter()
        .filter(|p| p.host != host)
        .map(p_rect)
        .collect();

    // Fast path: already valid and free of cross-host overlaps.
    if is_host_arrangement_valid(layout, host) {
        let overlaps_other = host_indices.iter().any(|&idx| {
            let r = p_rect(&layout.placements[idx]);
            other_rects.iter().any(|o| rects_overlap_i64(r, *o))
        });
        if !overlaps_other {
            return layout.clone();
        }
    }

    let k = host_indices.len();
    let orig_rects: Vec<RectI64> = host_indices
        .iter()
        .map(|&idx| p_rect(&layout.placements[idx]))
        .collect();

    // Choose the largest already-valid (non-overlapping, edge-connected) component of `host`
    // as the stationary anchor set; fall back to the first non-overlapping display.
    let mut best_component: Vec<usize> = Vec::new();
    let mut comp_visited = vec![false; k];
    for start in 0..k {
        if comp_visited[start] {
            continue;
        }
        let mut comp = Vec::new();
        let mut q = VecDeque::new();
        comp_visited[start] = true;
        q.push_back(start);
        while let Some(u) = q.pop_front() {
            comp.push(u);
            for v in 0..k {
                if !comp_visited[v] && rects_share_host_edge_i64(orig_rects[u], orig_rects[v]) {
                    comp_visited[v] = true;
                    q.push_back(v);
                }
            }
        }
        // Only keep displays in this component that don't overlap each other or other hosts.
        let valid_comp = comp.iter().enumerate().all(|(ai, &a)| {
            !other_rects
                .iter()
                .any(|o| rects_overlap_i64(orig_rects[a], *o))
                && comp[(ai + 1)..]
                    .iter()
                    .all(|&b| !rects_overlap_i64(orig_rects[a], orig_rects[b]))
        });
        if valid_comp && comp.len() > best_component.len() {
            best_component = comp;
        }
    }
    if best_component.is_empty() {
        let Some(anchor) = orig_rects.iter().position(|r| {
            !other_rects.iter().any(|o| rects_overlap_i64(*r, *o))
        }) else {
            return layout.clone();
        };
        best_component.push(anchor);
    }

    let mut placed_mask = vec![false; k];
    let mut final_rects = orig_rects.clone();
    let mut placed_list: Vec<usize> = Vec::with_capacity(k);
    for &idx in &best_component {
        placed_mask[idx] = true;
        placed_list.push(idx);
    }

    // Greedily attach each remaining display of `host` to the nearest valid touching edge of
    // the already-placed component.
    while placed_list.len() < k {
        // Pick the unplaced display closest to any already-placed display.
        let mut next_u = None;
        let mut next_dist2 = i128::MAX;
        for u in 0..k {
            if placed_mask[u] {
                continue;
            }
            let ru = orig_rects[u];
            let min_d2 = placed_list
                .iter()
                .map(|&p| rect_gap_dist2_i128(ru, final_rects[p]))
                .min()
                .unwrap_or(i128::MAX);
            if min_d2 < next_dist2 {
                next_dist2 = min_d2;
                next_u = Some(u);
            }
        }
        let u = next_u.expect("at least one unplaced display");
        let ru = orig_rects[u];
        let uw = ru.right - ru.left;
        let uh = ru.bottom - ru.top;

        let mut best_clean: Option<(i128, i64, i64)> = None;

        let mut consider = |cand_x: i64, cand_y: i64| {
            let cand = RectI64 {
                left: cand_x,
                right: cand_x + uw,
                top: cand_y,
                bottom: cand_y + uh,
            };
            if placed_list
                .iter()
                .any(|&p| rects_overlap_i64(cand, final_rects[p]))
            {
                return;
            }
            if !placed_list
                .iter()
                .any(|&p| rects_share_host_edge_i64(cand, final_rects[p]))
            {
                return;
            }
            let dx = i128::from(cand_x - ru.left);
            let dy = i128::from(cand_y - ru.top);
            let d2 = dx * dx + dy * dy;
            let key = (d2, cand_x, cand_y);
            let hits_other = other_rects.iter().any(|o| rects_overlap_i64(cand, *o));
            if !hits_other && best_clean.is_none_or(|b| key < b) {
                best_clean = Some(key);
            }
        };

        // Generate candidate touching positions along all 4 sides of every placed display,
        // including obstacle-clearing slides along each edge.
        for &p_idx in &placed_list {
            let rp = final_rects[p_idx];
            let pw = rp.right - rp.left;
            let ph = rp.bottom - rp.top;
            let min_ov_v = i64::from(MIN_HOST_EDGE_OVERLAP).min(uh).min(ph).max(1);
            let min_ov_h = i64::from(MIN_HOST_EDGE_OVERLAP).min(uw).min(pw).max(1);

            let y_lo = rp.top - uh + min_ov_v;
            let y_hi = rp.bottom - min_ov_v;
            if y_lo <= y_hi {
                let mut ys = vec![ru.top.clamp(y_lo, y_hi), y_lo, y_hi, rp.top, rp.bottom - uh];
                for o in other_rects
                    .iter()
                    .chain(placed_list.iter().map(|&idx| &final_rects[idx]))
                {
                    ys.push(o.top - uh);
                    ys.push(o.bottom);
                }
                for cand_x in [rp.right, rp.left - uw] {
                    for &y in &ys {
                        if y >= y_lo && y <= y_hi {
                            consider(cand_x, y);
                        }
                    }
                }
            }

            let x_lo = rp.left - uw + min_ov_h;
            let x_hi = rp.right - min_ov_h;
            if x_lo <= x_hi {
                let mut xs = vec![ru.left.clamp(x_lo, x_hi), x_lo, x_hi, rp.left, rp.right - uw];
                for o in other_rects
                    .iter()
                    .chain(placed_list.iter().map(|&idx| &final_rects[idx]))
                {
                    xs.push(o.left - uw);
                    xs.push(o.right);
                }
                for cand_y in [rp.bottom, rp.top - uh] {
                    for &x in &xs {
                        if x >= x_lo && x <= x_hi {
                            consider(x, cand_y);
                        }
                    }
                }
            }
        }

        if let Some((_, bx, by)) = best_clean {
            final_rects[u] = RectI64 {
                left: bx,
                right: bx + uw,
                top: by,
                bottom: by + uh,
            };
        } else {
            return layout.clone();
        }
        placed_mask[u] = true;
        placed_list.push(u);
    }

    let mut snapped = layout.clone();
    for (local_idx, &placement_idx) in host_indices.iter().enumerate() {
        snapped.placements[placement_idx].gx = final_rects[local_idx]
            .left
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
            as i32;
        snapped.placements[placement_idx].gy = final_rects[local_idx]
            .top
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX))
            as i32;
    }
    snapped
}

/// Resolve a cursor exit off side `dir` of `(host, display_id)` at display-local coordinates
/// `local_pt`, using [`DEFAULT_CORNER_DEADZONE`] (4 logical units).
///
/// Maps coordinates 1:1 in global units, clamped into the shared boundary segment and into
/// valid target display bounds `[0.0, w - 1] x [0.0, h - 1]`. Only crosses to a display owned
/// by a *different* host; returns `None` if no remote display shares that edge at `local_pt`
/// or if `local_pt` falls inside the corner dead-zone.
pub fn resolve_exit(
    layout: &Layout,
    host: HostId,
    display_id: u32,
    local_pt: Point,
    dir: Edge,
) -> Option<Target> {
    resolve_exit_with_deadzone(
        layout,
        host,
        display_id,
        local_pt,
        dir,
        DEFAULT_CORNER_DEADZONE,
    )
}

/// Same as [`resolve_exit`], with a configurable `corner_deadzone` (in logical units).
pub fn resolve_exit_with_deadzone(
    layout: &Layout,
    host: HostId,
    display_id: u32,
    local_pt: Point,
    dir: Edge,
    corner_deadzone: f64,
) -> Option<Target> {
    let src = layout
        .placements
        .iter()
        .find(|p| p.host == host && p.display_id == display_id)?;

    if src.w == 0 || src.h == 0 {
        return None;
    }

    let g_coord = match dir {
        Edge::Left | Edge::Right => {
            let h = f64::from(src.h);
            let dz = edge_deadzone(src.h, corner_deadzone);
            if dz > 0.0 && (local_pt.y < dz || local_pt.y > h - dz) {
                return None;
            }
            f64::from(src.gy) + local_pt.y.clamp(0.0, h)
        }
        Edge::Top | Edge::Bottom => {
            let w = f64::from(src.w);
            let dz = edge_deadzone(src.w, corner_deadzone);
            if dz > 0.0 && (local_pt.x < dz || local_pt.x > w - dz) {
                return None;
            }
            f64::from(src.gx) + local_pt.x.clamp(0.0, w)
        }
    };

    // Find an adjacent placement owned by a DIFFERENT host whose shared edge contains g_coord.
    let mut best: Option<(bool, &Placement, f64, f64)> = None;

    for dst in &layout.placements {
        if dst.host == host || dst.w == 0 || dst.h == 0 {
            continue;
        }
        let Some((seg_min, seg_max)) = shared_edge_segment(src, dst, dir) else {
            continue;
        };
        if g_coord < seg_min || g_coord > seg_max {
            continue;
        }
        let strict_inside = g_coord < seg_max;
        let is_better = match best {
            None => true,
            Some((best_strict, best_dst, _, _)) => {
                (strict_inside, std::cmp::Reverse((dst.host, dst.display_id)))
                    > (
                        best_strict,
                        std::cmp::Reverse((best_dst.host, best_dst.display_id)),
                    )
            }
        };
        if is_better {
            best = Some((strict_inside, dst, seg_min, seg_max));
        }
    }

    let (_, dst, seg_min, seg_max) = best?;
    let max_x = (f64::from(dst.w) - 1.0).max(0.0);
    let max_y = (f64::from(dst.h) - 1.0).max(0.0);
    let clamped_g = g_coord.clamp(seg_min, seg_max);

    let (x, y) = match dir {
        Edge::Right => (0.0, (clamped_g - f64::from(dst.gy)).clamp(0.0, max_y)),
        Edge::Left => (max_x, (clamped_g - f64::from(dst.gy)).clamp(0.0, max_y)),
        Edge::Bottom => ((clamped_g - f64::from(dst.gx)).clamp(0.0, max_x), 0.0),
        Edge::Top => ((clamped_g - f64::from(dst.gx)).clamp(0.0, max_x), max_y),
    };

    Some(Target {
        host: dst.host,
        display_id: dst.display_id,
        x,
        y,
    })
}

/// Check whether a local cursor whose post-move position is `local_pt` on `(host, display_id)`
/// with movement delta `(dx, dy)` crosses out onto another host's display.
///
/// Both Windows (`WH_MOUSE_LL`) and macOS (`CGEventTap`) deliver the post-move cursor position
/// alongside that move's delta, so `(dx, dy)` is NOT added to `local_pt` a second time. Instead,
/// a crossing triggers only when `local_pt` is already at/past the outer edge (robust to both
/// `[0, extent - 1]` clamped and `[0, extent]` boundary conventions) AND `(dx, dy)` points outward
/// AND [`resolve_exit_with_deadzone`] finds a remote target.
pub fn check_local_exit(
    layout: &Layout,
    host: HostId,
    display_id: u32,
    local_pt: Point,
    dx: f64,
    dy: f64,
    corner_deadzone: f64,
) -> Option<Target> {
    check_local_exit_with_edge(layout, host, display_id, local_pt, dx, dy, corner_deadzone)
        .map(|(_, target)| target)
}

/// Same as [`check_local_exit`], also returning the [`Edge`] of `display_id` that was crossed.
pub fn check_local_exit_with_edge(
    layout: &Layout,
    host: HostId,
    display_id: u32,
    local_pt: Point,
    dx: f64,
    dy: f64,
    corner_deadzone: f64,
) -> Option<(Edge, Target)> {
    let src = layout
        .placements
        .iter()
        .find(|p| p.host == host && p.display_id == display_id)?;

    if src.w == 0 || src.h == 0 {
        return None;
    }

    let max_x = (f64::from(src.w) - 1.0).max(0.0);
    let max_y = (f64::from(src.h) - 1.0).max(0.0);

    let mut candidates: Vec<(f64, Edge, Point)> = Vec::with_capacity(2);

    if dx < 0.0 && local_pt.x <= EDGE_EPSILON {
        let cross_y = local_pt.y.clamp(0.0, f64::from(src.h));
        candidates.push((-dx, Edge::Left, Point::new(0.0, cross_y)));
    } else if dx > 0.0 && local_pt.x >= max_x - EDGE_EPSILON {
        let cross_y = local_pt.y.clamp(0.0, f64::from(src.h));
        candidates.push((dx, Edge::Right, Point::new(max_x, cross_y)));
    }

    if dy < 0.0 && local_pt.y <= EDGE_EPSILON {
        let cross_x = local_pt.x.clamp(0.0, f64::from(src.w));
        candidates.push((-dy, Edge::Top, Point::new(cross_x, 0.0)));
    } else if dy > 0.0 && local_pt.y >= max_y - EDGE_EPSILON {
        let cross_x = local_pt.x.clamp(0.0, f64::from(src.w));
        candidates.push((dy, Edge::Bottom, Point::new(cross_x, max_y)));
    }

    // If two edges are hit simultaneously (corner with deadzone == 0), prefer the dominant
    // outward motion axis.
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));

    for (_, dir, cross_pt) in candidates {
        if let Some(target) =
            resolve_exit_with_deadzone(layout, host, display_id, cross_pt, dir, corner_deadzone)
        {
            return Some((dir, target));
        }
    }

    None
}

// Even a display shorter than twice the configured guard needs an exit pixel.
fn edge_deadzone(length: u32, requested: f64) -> f64 {
    requested.clamp(0.0, f64::from(length.saturating_sub(1) / 2))
}

/// Internal helper: find the positive-length shared segment `[min, max]`
/// along `dir` between `src` and `dst`, if `dst` is flush against `src` on side `dir`.
fn shared_edge_segment(src: &Placement, dst: &Placement, dir: Edge) -> Option<(f64, f64)> {
    let (touching, seg_min, seg_max) = match dir {
        Edge::Right => (
            dst.left() == src.right(),
            src.top().max(dst.top()),
            src.bottom().min(dst.bottom()),
        ),
        Edge::Left => (
            dst.right() == src.left(),
            src.top().max(dst.top()),
            src.bottom().min(dst.bottom()),
        ),
        Edge::Bottom => (
            dst.top() == src.bottom(),
            src.left().max(dst.left()),
            src.right().min(dst.right()),
        ),
        Edge::Top => (
            dst.bottom() == src.top(),
            src.left().max(dst.left()),
            src.right().min(dst.right()),
        ),
    };

    if touching && seg_max > seg_min {
        Some((seg_min as f64, seg_max as f64))
    } else {
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct RectI64 {
    left: i64,
    right: i64,
    top: i64,
    bottom: i64,
}

#[inline]
fn p_rect(p: &Placement) -> RectI64 {
    RectI64 {
        left: p.left(),
        right: p.right(),
        top: p.top(),
        bottom: p.bottom(),
    }
}

#[inline]
fn rects_overlap_i64(a: RectI64, b: RectI64) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

#[inline]
fn rects_share_edge_i64(a: RectI64, b: RectI64) -> bool {
    let v_touch =
        (a.right == b.left || b.right == a.left) && a.top.max(b.top) < a.bottom.min(b.bottom);
    let h_touch =
        (a.bottom == b.top || b.bottom == a.top) && a.left.max(b.left) < a.right.min(b.right);
    v_touch || h_touch
}

#[inline]
fn rects_share_host_edge_i64(a: RectI64, b: RectI64) -> bool {
    let min_v = i64::from(MIN_HOST_EDGE_OVERLAP)
        .min(a.bottom - a.top)
        .min(b.bottom - b.top)
        .max(1);
    let min_h = i64::from(MIN_HOST_EDGE_OVERLAP)
        .min(a.right - a.left)
        .min(b.right - b.left)
        .max(1);
    let v_touch = (a.right == b.left || b.right == a.left)
        && (a.bottom.min(b.bottom) - a.top.max(b.top)) >= min_v;
    let h_touch = (a.bottom == b.top || b.bottom == a.top)
        && (a.right.min(b.right) - a.left.max(b.left)) >= min_h;
    v_touch || h_touch
}

#[inline]
fn rect_gap_dist2_i128(a: RectI64, b: RectI64) -> i128 {
    let dx = if a.right < b.left {
        i128::from(b.left - a.right)
    } else if b.right < a.left {
        i128::from(a.left - b.right)
    } else {
        0
    };
    let dy = if a.bottom < b.top {
        i128::from(b.top - a.bottom)
    } else if b.bottom < a.top {
        i128::from(a.top - b.bottom)
    } else {
        0
    };
    dx * dx + dy * dy
}

/// Group placements by host (convenience helper for layout manipulation).
pub fn placements_by_host(layout: &Layout) -> HashMap<HostId, Vec<Placement>> {
    let mut map: HashMap<HostId, Vec<Placement>> = HashMap::new();
    for &p in &layout.placements {
        map.entry(p.host).or_default().push(p);
    }
    map
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;
    use seam_proto::Os;

    fn host_id(n: u128) -> HostId {
        Uuid::from_u128(n)
    }

    fn disp(
        id: u32,
        local_x: i32,
        local_y: i32,
        width: u32,
        height: u32,
        primary: bool,
    ) -> DisplayInfo {
        DisplayInfo {
            id,
            name: format!("Display {id}"),
            local_x,
            local_y,
            width,
            height,
            scale: 1.0,
            primary,
        }
    }

    fn placement(host: HostId, display_id: u32, gx: i32, gy: i32, w: u32, h: u32) -> Placement {
        Placement {
            host,
            display_id,
            gx,
            gy,
            w,
            h,
        }
    }

    #[test]
    fn auto_layout_preserves_internal_arrangement_and_touches() {
        let a = HostInfo {
            id: host_id(1),
            name: "Win".into(),
            os: Os::Windows,
            displays: vec![
                disp(1, 0, 0, 1920, 1080, true),
                disp(2, -1920, 100, 1920, 1080, false),
            ],
        };
        let b = HostInfo {
            id: host_id(2),
            name: "Mac".into(),
            os: Os::MacOs,
            displays: vec![
                disp(10, 0, 0, 1512, 982, true),
                disp(11, 0, -1080, 1920, 1080, false),
            ],
        };

        let layout = auto_layout(&[a.clone(), b.clone()], host_id(1));
        let report = validate_layout(&layout);
        assert!(report.is_valid(), "errors: {:?}", report.errors);
        assert!(
            report.warnings.is_empty(),
            "warnings: {:?}",
            report.warnings
        );

        // Host A internal relative offset preserved: disp(1) - disp(2) == (1920, -100).
        let a1 = layout
            .placements
            .iter()
            .find(|p| p.display_id == 1)
            .unwrap();
        let a2 = layout
            .placements
            .iter()
            .find(|p| p.display_id == 2)
            .unwrap();
        assert_eq!(a1.gx - a2.gx, 1920);
        assert_eq!(a1.gy - a2.gy, -100);

        // Host B internal relative offset preserved: disp(10) - disp(11) == (0, 1080).
        let b10 = layout
            .placements
            .iter()
            .find(|p| p.display_id == 10)
            .unwrap();
        let b11 = layout
            .placements
            .iter()
            .find(|p| p.display_id == 11)
            .unwrap();
        assert_eq!(b10.gx - b11.gx, 0);
        assert_eq!(b10.gy - b11.gy, 1080);

        // Host B sits flush to the right of Host A.
        assert_eq!(b11.gx, a1.gx + a1.w as i32);
    }

    #[test]
    fn validation_detects_overlaps_duplicates_isolated_and_disconnected() {
        let h1 = host_id(1);
        let h2 = host_id(2);
        let h3 = host_id(3);

        // Overlapping placements.
        let overlap_layout = Layout::new(
            1,
            h1,
            vec![
                placement(h1, 1, 0, 0, 1920, 1080),
                placement(h2, 1, 1919, 0, 1920, 1080),
            ],
        );
        let rep = validate_layout(&overlap_layout);
        assert!(!rep.is_valid());
        assert!(matches!(rep.errors[0], LayoutError::Overlap { .. }));

        // Gap between two displays -> valid, with isolated + disconnected warnings.
        let gap_layout = Layout::new(
            1,
            h1,
            vec![
                placement(h1, 1, 0, 0, 1920, 1080),
                placement(h2, 1, 1921, 0, 1920, 1080),
            ],
        );
        let rep = validate_layout(&gap_layout);
        assert!(rep.is_valid());
        assert_eq!(
            rep.warnings
                .iter()
                .filter(|w| matches!(w, LayoutWarning::IsolatedDisplay { .. }))
                .count(),
            2
        );
        assert!(rep
            .warnings
            .contains(&LayoutWarning::DisconnectedGraph { components: 2 }));

        // Touching ONLY at a corner does not count as sharing an edge.
        let corner_only = Layout::new(
            1,
            h1,
            vec![
                placement(h1, 1, 0, 0, 1000, 1000),
                placement(h2, 1, 1000, 1000, 1000, 1000),
            ],
        );
        let rep = validate_layout(&corner_only);
        assert!(rep.is_valid());
        assert_eq!(
            rep.warnings
                .iter()
                .filter(|w| matches!(w, LayoutWarning::IsolatedDisplay { .. }))
                .count(),
            2
        );

        // Two pairs of displays touching internally, separated from each other -> DisconnectedGraph
        // warning even though no single display is isolated.
        let two_islands = Layout::new(
            1,
            h1,
            vec![
                placement(h1, 1, 0, 0, 1000, 1000),
                placement(h1, 2, 1000, 0, 1000, 1000),
                placement(h2, 1, 3000, 0, 1000, 1000),
                placement(h3, 1, 4000, 0, 1000, 1000),
            ],
        );
        let rep = validate_layout(&two_islands);
        assert!(rep.is_valid());
        assert_eq!(
            rep.warnings,
            vec![LayoutWarning::DisconnectedGraph { components: 2 }]
        );
    }

    #[test]
    fn resolve_exit_all_four_directions() {
        let center = host_id(1);
        let left_h = host_id(2);
        let right_h = host_id(3);
        let top_h = host_id(4);
        let bottom_h = host_id(5);

        let layout = Layout::new(
            1,
            center,
            vec![
                placement(center, 1, 0, 0, 1920, 1080),
                placement(left_h, 2, -1920, 0, 1920, 1080),
                placement(right_h, 3, 1920, 0, 1920, 1080),
                placement(top_h, 4, 0, -1080, 1920, 1080),
                placement(bottom_h, 5, 0, 1080, 1920, 1080),
            ],
        );

        assert_eq!(
            resolve_exit(&layout, center, 1, Point::new(0.0, 500.0), Edge::Left),
            Some(Target {
                host: left_h,
                display_id: 2,
                x: 1919.0,
                y: 500.0,
            })
        );
        assert_eq!(
            resolve_exit(&layout, center, 1, Point::new(1919.0, 500.0), Edge::Right),
            Some(Target {
                host: right_h,
                display_id: 3,
                x: 0.0,
                y: 500.0,
            })
        );
        assert_eq!(
            resolve_exit(&layout, center, 1, Point::new(800.0, 0.0), Edge::Top),
            Some(Target {
                host: top_h,
                display_id: 4,
                x: 800.0,
                y: 1079.0,
            })
        );
        assert_eq!(
            resolve_exit(&layout, center, 1, Point::new(800.0, 1079.0), Edge::Bottom),
            Some(Target {
                host: bottom_h,
                display_id: 5,
                x: 800.0,
                y: 0.0,
            })
        );
    }

    #[test]
    fn resolve_exit_partial_overlap_and_different_heights_1_to_1_mapping() {
        let a = host_id(1);
        let b = host_id(2);

        // A is [0..1920, 0..1080]; B is shorter and offset down: [1920..3360, 200..1000] (h=800).
        let layout = Layout::new(
            1,
            a,
            vec![
                placement(a, 1, 0, 0, 1920, 1080),
                placement(b, 2, 1920, 200, 1440, 800),
            ],
        );

        // Above B's top (global y = 150) -> no neighbor there.
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 150.0), Edge::Right),
            None
        );

        // Below B's bottom (global y = 1050) -> no neighbor there.
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 1050.0), Edge::Right),
            None
        );

        // Inside shared segment [200, 1000]: global y = 500 maps 1:1 to B local y = 300 (NOT proportional!).
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 500.0), Edge::Right),
            Some(Target {
                host: b,
                display_id: 2,
                x: 0.0,
                y: 300.0,
            })
        );

        // Exact shared segment bottom boundary (global y = 1000) clamps strictly inside B (799.0).
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 1000.0), Edge::Right),
            Some(Target {
                host: b,
                display_id: 2,
                x: 0.0,
                y: 799.0,
            })
        );

        // Return from B back to A at B local y = 300 -> global y = 500 -> A local y = 500.
        assert_eq!(
            resolve_exit(&layout, b, 2, Point::new(0.0, 300.0), Edge::Left),
            Some(Target {
                host: a,
                display_id: 1,
                x: 1919.0,
                y: 500.0,
            })
        );
    }

    #[test]
    fn resolve_exit_gaps_and_same_host_blocked() {
        let a = host_id(1);
        let b = host_id(2);

        // 1-unit gap prevents crossing.
        let gapped = Layout::new(
            1,
            a,
            vec![
                placement(a, 1, 0, 0, 1920, 1080),
                placement(b, 2, 1921, 0, 1920, 1080),
            ],
        );
        assert_eq!(
            resolve_exit(&gapped, a, 1, Point::new(1919.0, 500.0), Edge::Right),
            None
        );

        // Same-host adjacent displays do NOT trigger resolve_exit (OS handles same-host moves).
        let same_host = Layout::new(
            1,
            a,
            vec![
                placement(a, 1, 0, 0, 1920, 1080),
                placement(a, 2, 1920, 0, 1920, 1080),
            ],
        );
        assert_eq!(
            resolve_exit(&same_host, a, 1, Point::new(1919.0, 500.0), Edge::Right),
            None
        );
    }

    #[test]
    fn resolve_exit_corner_deadzone() {
        let a = host_id(1);
        let b = host_id(2);
        let layout = Layout::new(
            1,
            a,
            vec![
                placement(a, 1, 0, 0, 1920, 1080),
                placement(b, 2, 1920, 0, 1920, 1080),
            ],
        );

        // Within 4 units of top or bottom corner -> blocked.
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 0.0), Edge::Right),
            None
        );
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 3.99), Edge::Right),
            None
        );
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 1076.01), Edge::Right),
            None
        );
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 1079.0), Edge::Right),
            None
        );

        // Exactly at 4.0 and 1076.0 -> crosses cleanly.
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 4.0), Edge::Right),
            Some(Target {
                host: b,
                display_id: 2,
                x: 0.0,
                y: 4.0,
            })
        );
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 1076.0), Edge::Right),
            Some(Target {
                host: b,
                display_id: 2,
                x: 0.0,
                y: 1076.0,
            })
        );

        // Zero deadzone disables corner blocking.
        assert_eq!(
            resolve_exit_with_deadzone(&layout, a, 1, Point::new(1919.0, 0.0), Edge::Right, 0.0),
            Some(Target {
                host: b,
                display_id: 2,
                x: 0.0,
                y: 0.0,
            })
        );
    }

    #[test]
    fn resolve_exit_two_stacked_remote_monitors_on_one_edge() {
        let a = host_id(1);
        let b = host_id(2);
        let c = host_id(3);

        let layout = Layout::new(
            1,
            a,
            vec![
                placement(a, 1, 0, 0, 1920, 1080),
                placement(b, 2, 1920, 0, 1280, 540),
                placement(c, 3, 1920, 540, 1280, 540),
            ],
        );

        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 200.0), Edge::Right),
            Some(Target {
                host: b,
                display_id: 2,
                x: 0.0,
                y: 200.0,
            })
        );
        // At exact seam y = 540.0, prefers half-open [540, 1080) -> host C at local y = 0.0.
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 540.0), Edge::Right),
            Some(Target {
                host: c,
                display_id: 3,
                x: 0.0,
                y: 0.0,
            })
        );
        assert_eq!(
            resolve_exit(&layout, a, 1, Point::new(1919.0, 900.0), Edge::Right),
            Some(Target {
                host: c,
                display_id: 3,
                x: 0.0,
                y: 360.0,
            })
        );
    }

    #[test]
    fn snap_edges_and_host_group_without_overlap() {
        let a = host_id(1);
        let b = host_id(2);

        let layout = Layout::new(
            1,
            a,
            vec![
                placement(a, 1, 0, 0, 1920, 1080),
                placement(b, 10, 2000, 50, 1440, 900),
                placement(b, 11, 3440, 50, 1440, 900),
            ],
        );

        // Dragging B(10) near A's right edge and top alignment -> snaps to (1920, 0).
        assert_eq!(snap(&layout, DisplayRef::new(b, 10), (1928, 7)), (1920, 0));

        // Dragging B(10) slightly overlapping A's right edge (within 12) -> pushes flush to 1920.
        assert_eq!(
            snap(&layout, DisplayRef::new(b, 10), (1914, 200)),
            (1920, 200)
        );

        // Dragging outside threshold (13 units away horizontally, mid-height) -> unchanged.
        assert_eq!(
            snap(&layout, DisplayRef::new(b, 10), (1933, 200)),
            (1933, 200)
        );

        // Host-group move translates sibling B(11) by the exact same delta.
        let moved = move_display_group(&layout, b, 10, 1920, 0).unwrap();
        let b10 = moved
            .placements
            .iter()
            .find(|p| p.display_id == 10)
            .unwrap();
        let b11 = moved
            .placements
            .iter()
            .find(|p| p.display_id == 11)
            .unwrap();
        assert_eq!((b10.gx, b10.gy), (1920, 0));
        assert_eq!((b11.gx, b11.gy), (3360, 0));
    }

    #[test]
    fn layout_merge_rule_version_then_host_id() {
        let low = host_id(1);
        let high = host_id(2);

        let v1_high = Layout::new(1, high, vec![]);
        let v2_low = Layout::new(2, low, vec![]);
        let v2_high = Layout::new(2, high, vec![]);

        // Higher version always wins.
        assert_eq!(merge_layout(&v1_high, &v2_low), &v2_low);
        assert_eq!(merge_layout(&v2_low, &v1_high), &v2_low);

        // Equal version -> higher HostId wins.
        assert_eq!(merge_layout(&v2_low, &v2_high), &v2_high);
        assert_eq!(merge_layout(&v2_high, &v2_low), &v2_high);

        // Identical version and HostId -> keeps current.
        assert!(!layout_precedes(&v2_high, &v2_high));

        // SpaceOptions follows the identical (version, updated_by) LWW merge rule.
        let o1_high = SpaceOptions::new(1, high, false, seam_proto::ModifierLayout::None);
        let o2_low = SpaceOptions::new(2, low, true, seam_proto::ModifierLayout::Positional);
        let o2_high = SpaceOptions::new(2, high, false, seam_proto::ModifierLayout::CtrlCmdSwap);
        assert_eq!(merge_space_options(&o1_high, &o2_low), &o2_low);
        assert_eq!(merge_space_options(&o2_low, &o1_high), &o2_low);
        assert_eq!(merge_space_options(&o2_low, &o2_high), &o2_high);
        assert_eq!(merge_space_options(&o2_high, &o2_low), &o2_high);
        assert!(!space_options_precedes(&o2_high, &o2_high));
    }

    #[test]
    fn find_display_at_host_point_maps_and_clamps() {
        let displays = vec![
            disp(1, 0, 0, 1920, 1080, true),
            disp(2, -1920, 0, 1920, 1080, false),
        ];

        assert_eq!(
            find_display_at_host_point(&displays, 100.0, 200.0),
            Some((1, 100.0, 200.0))
        );
        assert_eq!(
            find_display_at_host_point(&displays, -500.0, 300.0),
            Some((2, 1420.0, 300.0))
        );
        // Slightly outside right edge clamps to rightmost display.
        assert_eq!(
            find_display_at_host_point(&displays, 1925.0, 500.0),
            Some((1, 1919.0, 500.0))
        );
    }

    #[test]
    fn check_local_exit_does_not_double_count_delta_and_handles_edge_conventions() {
        let center = host_id(1);
        let left_h = host_id(2);
        let right_h = host_id(3);
        let top_h = host_id(4);
        let bottom_h = host_id(5);

        let layout = Layout::new(
            1,
            center,
            vec![
                placement(center, 1, 0, 0, 1920, 1080),
                placement(left_h, 2, -1920, 0, 1920, 1080),
                placement(right_h, 3, 1920, 0, 1920, 1080),
                placement(top_h, 4, 0, -1080, 1920, 1080),
                placement(bottom_h, 5, 0, 1080, 1920, 1080),
            ],
        );

        // Post-move positions strictly inside the display must NEVER cross even with large deltas
        // (regression test: previously `x + dx > max_x` double-counted delta and crossed early).
        assert_eq!(
            check_local_exit(
                &layout,
                center,
                1,
                Point::new(1900.0, 500.0),
                50.0,
                0.0,
                DEFAULT_CORNER_DEADZONE,
            ),
            None
        );
        assert_eq!(
            check_local_exit(
                &layout,
                center,
                1,
                Point::new(1918.0, 500.0),
                10.0,
                0.0,
                DEFAULT_CORNER_DEADZONE,
            ),
            None
        );
        assert_eq!(
            check_local_exit(
                &layout,
                center,
                1,
                Point::new(1.0, 500.0),
                -25.0,
                0.0,
                DEFAULT_CORNER_DEADZONE,
            ),
            None
        );
        assert_eq!(
            check_local_exit(
                &layout,
                center,
                1,
                Point::new(500.0, 1.0),
                0.0,
                -25.0,
                DEFAULT_CORNER_DEADZONE,
            ),
            None
        );
        assert_eq!(
            check_local_exit(
                &layout,
                center,
                1,
                Point::new(500.0, 1078.0),
                0.0,
                25.0,
                DEFAULT_CORNER_DEADZONE,
            ),
            None
        );

        // At right edge: both Windows (`width - 1 = 1919.0`), macOS subpixel (`1919.75`), and
        // exact boundary (`1920.0`) cross when dx > 0, and do NOT cross when dx <= 0.
        for x in [1919.0, 1919.75, 1920.0] {
            assert_eq!(
                check_local_exit(
                    &layout,
                    center,
                    1,
                    Point::new(x, 500.0),
                    5.0,
                    0.0,
                    DEFAULT_CORNER_DEADZONE,
                ),
                Some(Target {
                    host: right_h,
                    display_id: 3,
                    x: 0.0,
                    y: 500.0,
                }),
                "expected right-edge crossing at x={x}"
            );
            assert_eq!(
                check_local_exit(
                    &layout,
                    center,
                    1,
                    Point::new(x, 500.0),
                    0.0,
                    5.0,
                    DEFAULT_CORNER_DEADZONE,
                ),
                None
            );
            assert_eq!(
                check_local_exit(
                    &layout,
                    center,
                    1,
                    Point::new(x, 500.0),
                    -2.0,
                    0.0,
                    DEFAULT_CORNER_DEADZONE,
                ),
                None
            );
        }

        // Left, top, and bottom edges cross when at/over the edge AND moving outward.
        assert_eq!(
            check_local_exit(
                &layout,
                center,
                1,
                Point::new(0.0, 500.0),
                -2.0,
                0.0,
                DEFAULT_CORNER_DEADZONE,
            ),
            Some(Target {
                host: left_h,
                display_id: 2,
                x: 1919.0,
                y: 500.0,
            })
        );
        assert_eq!(
            check_local_exit(
                &layout,
                center,
                1,
                Point::new(500.0, 0.0),
                0.0,
                -2.0,
                DEFAULT_CORNER_DEADZONE,
            ),
            Some(Target {
                host: top_h,
                display_id: 4,
                x: 500.0,
                y: 1079.0,
            })
        );
        for y in [1079.0, 1079.5, 1080.0] {
            assert_eq!(
                check_local_exit(
                    &layout,
                    center,
                    1,
                    Point::new(500.0, y),
                    0.0,
                    2.0,
                    DEFAULT_CORNER_DEADZONE,
                ),
                Some(Target {
                    host: bottom_h,
                    display_id: 5,
                    x: 500.0,
                    y: 0.0,
                })
            );
        }
    }

    #[test]
    fn sync_host_displays_preserves_primary_anchor_when_secondary_rearranged() {
        let h1 = host_id(1);
        let h2 = host_id(2);
        // Secondary display appears BEFORE primary in placements; host h2 sits at global offset (1920, 100).
        let mut layout = Layout::new(
            1,
            h1,
            vec![
                placement(h1, 1, 0, 0, 1920, 1080),
                placement(h2, 20, 3840, 100, 1440, 900),
                placement(h2, 10, 1920, 100, 1920, 1080),
            ],
        );

        // User moves secondary display 20 below primary display 10 in OS Display Settings.
        let updated_h2 = HostInfo {
            id: h2,
            name: "Mac".into(),
            os: Os::MacOs,
            displays: vec![
                disp(10, 0, 0, 1920, 1080, true),
                disp(20, 0, 1080, 1440, 900, false),
            ],
        };

        sync_host_displays(&mut layout, &updated_h2);

        let p10 = layout
            .placements
            .iter()
            .find(|p| p.host == h2 && p.display_id == 10)
            .unwrap();
        let p20 = layout
            .placements
            .iter()
            .find(|p| p.host == h2 && p.display_id == 20)
            .unwrap();
        // Primary display stays at its preserved global offset (1920, 100); secondary moves relative to it.
        assert_eq!((p10.gx, p10.gy), (1920, 100));
        assert_eq!((p20.gx, p20.gy), (1920, 1180));
    }

    #[test]
    fn validate_layout_rejects_excessive_placements_and_out_of_range_geometry() {
        let h1 = host_id(1);
        let placements: Vec<Placement> = (0..=(MAX_LAYOUT_PLACEMENTS as u32))
            .map(|i| placement(h1, i, (i as i32) * 100, 0, 100, 100))
            .collect();
        let big = Layout::new(1, h1, placements);
        let report = validate_layout(&big);
        assert!(!report.is_valid());
        assert!(matches!(
            report.errors.as_slice(),
            [LayoutError::TooManyPlacements { .. }]
        ));

        let out_of_bounds = Layout::new(
            1,
            h1,
            vec![
                placement(h1, 1, MAX_CANVAS_COORD + 1, 0, 1920, 1080),
                placement(h1, 2, 0, 0, MAX_DISPLAY_DIM + 1, 1080),
                placement(h1, 3, i32::MIN, 0, 1920, 1080),
            ],
        );
        let report2 = validate_layout(&out_of_bounds);
        assert!(!report2.is_valid());
        assert_eq!(
            report2
                .errors
                .iter()
                .filter(|e| matches!(e, LayoutError::OutOfRange { .. }))
                .count(),
            3
        );
    }

    #[test]
    fn migrate_v2_layout_expands_block_and_defaults_locks_to_true() {
        let win = host_id(1);
        let mac = host_id(2);

        let win_host = HostInfo {
            id: win,
            name: "WinPC".into(),
            os: Os::Windows,
            displays: vec![
                disp(1, 0, 0, 1920, 1080, true),
                disp(2, 1920, 0, 1920, 1080, false),
            ],
        };
        let mac_host = HostInfo {
            id: mac,
            name: "MacBook".into(),
            os: Os::MacOs,
            displays: vec![
                disp(10, 0, 0, 1512, 982, true),
                disp(11, 1512, -400, 1080, 1920, false),
            ],
        };

        // Simulate a v0.2 layout with empty `host_locks` and a legacy block entry for Mac.
        let v2_layout = Layout::new(
            5,
            win,
            vec![
                placement(win, 1, 0, 0, 1920, 1080),
                placement(win, 2, 1920, 0, 1920, 1080),
                placement(mac, 0, 3840, 0, 2592, 1920),
            ],
        );
        assert!(v2_layout.host_locks.is_empty());
        assert!(v2_layout.is_host_locked(win));
        assert!(v2_layout.is_host_locked(mac));

        let migrated = migrate_v2_layout(&v2_layout, &[win_host.clone(), mac_host.clone()]);
        assert!(migrated.is_host_locked(win));
        assert!(migrated.is_host_locked(mac));
        assert_eq!(migrated.host_locks.get(&win), Some(&true));
        assert_eq!(migrated.host_locks.get(&mac), Some(&true));
        assert!(host_relative_arrangement_matches(&migrated, &win_host));
        assert!(host_relative_arrangement_matches(&migrated, &mac_host));
        let rep = validate_layout(&migrated);
        assert!(rep.is_valid(), "migrated layout errors: {:?}", rep.errors);
    }

    #[test]
    fn validate_and_snap_host_displays_enforces_edge_overlap_and_avoids_other_hosts() {
        let win = host_id(1);
        let mac = host_id(2);

        // Win1 [0..1920, 0..1080], Win2 [1920..3840, 0..1080],
        // Mac vertical [3840..4920, 0..1920], MacBook disconnected at [2200..3712, 1080..2062]
        // (128 px gap from Mac vertical's left edge at 3840).
        let mut layout = Layout::new(
            2,
            win,
            vec![
                placement(win, 1, 0, 0, 1920, 1080),
                placement(win, 2, 1920, 0, 1920, 1080),
                placement(mac, 20, 3840, 0, 1080, 1920),
                placement(mac, 10, 2200, 1080, 1512, 982),
            ],
        );
        layout.set_host_locked(mac, false);

        let rep = validate_layout(&layout);
        assert!(!rep.is_valid());
        assert!(rep
            .errors
            .contains(&LayoutError::DisconnectedHostDisplays { host: mac }));
        assert!(!is_host_arrangement_valid(&layout, mac));

        // Snap Mac's displays: MacBook should slide right to x=2328 (flush against Mac vertical at 3840)
        // at y=1080 (still flush below Win2 and zero overlap with Win2!).
        let snapped = snap_host_displays(&layout, mac);
        let rep2 = validate_layout(&snapped);
        assert!(rep2.is_valid(), "snapped errors: {:?}", rep2.errors);
        assert!(is_host_arrangement_valid(&snapped, mac));

        let macbook = snapped
            .placements
            .iter()
            .find(|p| p.host == mac && p.display_id == 10)
            .unwrap();
        assert_eq!((macbook.gx, macbook.gy), (2328, 1080));

        // Preserve existing OS layouts even when only a short segment is shared.
        let tiny_overlap = Layout::new(
            1,
            mac,
            vec![
                placement(mac, 10, 0, 0, 1000, 1000),
                placement(mac, 20, 1000, 1000 - 4, 1000, 1000),
            ],
        );
        assert!(is_host_arrangement_valid(&tiny_overlap, mac));
        assert!(validate_layout(&tiny_overlap).is_valid());
        assert_eq!(snap_host_displays(&tiny_overlap, mac), tiny_overlap);
    }

    #[test]
    fn move_display_and_snap_display_respect_lock_arrangement() {
        let mac = host_id(2);
        let win = host_id(1);
        let mut layout = Layout::new(
            1,
            mac,
            vec![
                placement(win, 1, 0, 0, 1920, 1080),
                placement(mac, 10, 1920, 0, 1512, 982),
                placement(mac, 11, 3432, 0, 1080, 1920),
            ],
        );

        // Default locked: moving display 10 moves display 11 by the same delta.
        let moved_locked = move_display(&layout, mac, 10, 1920, 100).unwrap();
        let p11 = moved_locked
            .placements
            .iter()
            .find(|p| p.display_id == 11)
            .unwrap();
        assert_eq!((p11.gx, p11.gy), (3432, 100));

        // Unlocked: moving display 10 moves ONLY display 10; display 11 stays put.
        layout.set_host_locked(mac, false);
        let moved_unlocked = move_display(&layout, mac, 10, 1920, 100).unwrap();
        let p10 = moved_unlocked
            .placements
            .iter()
            .find(|p| p.display_id == 10)
            .unwrap();
        let p11_u = moved_unlocked
            .placements
            .iter()
            .find(|p| p.display_id == 11)
            .unwrap();
        assert_eq!((p10.gx, p10.gy), (1920, 100));
        assert_eq!((p11_u.gx, p11_u.gy), (3432, 0));

        // Unlocked magnetic snap snaps display 10 against sibling display 11 within 12 px.
        let snapped_pos = snap_display(&layout, DisplayRef::new(mac, 10), (1915, 4));
        assert_eq!(snapped_pos, (1920, 0));
    }

    #[test]
    fn owner_example_three_hosts_per_display_crossing_geometry() {
        // Owner's exact setup + a 3rd host on the far left:
        // - Host C (Linux/3rd): [-1920..0, 0..1080]
        // - Win (2 displays): Win1 [0..1920, 0..1080], Win2 [1920..3840, 0..1080]
        // - Mac (2 displays, unlocked):
        //     Mac external vertical (1080x1920): [3840..4920, 0..1920] (right of Win2)
        //     MacBook built-in (1512x982):       [2328..3840, 1080..2062] (below Win2, touching Mac vertical on right)
        let host_c = host_id(3);
        let win = host_id(1);
        let mac = host_id(2);

        let mut layout = Layout::new(
            1,
            win,
            vec![
                placement(host_c, 30, -1920, 0, 1920, 1080),
                placement(win, 1, 0, 0, 1920, 1080),
                placement(win, 2, 1920, 0, 1920, 1080),
                placement(mac, 20, 3840, 0, 1080, 1920),
                placement(mac, 10, 2328, 1080, 1512, 982),
            ],
        );
        layout.set_host_locked(mac, false);

        let rep = validate_layout(&layout);
        assert!(rep.is_valid(), "errors: {:?}", rep.errors);
        assert!(rep.warnings.is_empty(), "warnings: {:?}", rep.warnings);

        // 1. Leaving MacBook built-in upward at local x=500 -> global x=2828 -> Win2 local x=908, y=1079.
        let t_up = resolve_exit(&layout, mac, 10, Point::new(500.0, 0.0), Edge::Top).unwrap();
        assert_eq!(t_up.host, win);
        assert_eq!(t_up.display_id, 2);
        assert!((t_up.x - 908.0).abs() < 1e-6);
        assert!((t_up.y - 1079.0).abs() < 1e-6);

        // 2. Leaving Win2 downward at local x=908 -> MacBook local x=500, y=0.
        let t_down =
            resolve_exit(&layout, win, 2, Point::new(908.0, 1079.0), Edge::Bottom).unwrap();
        assert_eq!(t_down.host, mac);
        assert_eq!(t_down.display_id, 10);
        assert!((t_down.x - 500.0).abs() < 1e-6);
        assert!((t_down.y - 0.0).abs() < 1e-6);

        // 3. Leaving Win2 downward at local x=100 (global x=2020, left of MacBook [2328..3840]) -> None.
        assert_eq!(
            resolve_exit(&layout, win, 2, Point::new(100.0, 1079.0), Edge::Bottom),
            None
        );

        // 4. Leaving Mac external vertical LEFT in upper region (local y=600) -> Win2 right edge (1919, 600).
        let t_left_upper =
            resolve_exit(&layout, mac, 20, Point::new(0.0, 600.0), Edge::Left).unwrap();
        assert_eq!(t_left_upper.host, win);
        assert_eq!(t_left_upper.display_id, 2);
        assert!((t_left_upper.x - 1919.0).abs() < 1e-6);
        assert!((t_left_upper.y - 600.0).abs() < 1e-6);

        // 5. Leaving Mac external vertical LEFT in lower region (local y=1400, adjacent to MacBook) ->
        //    None (same-host transition stays native macOS!).
        assert_eq!(
            resolve_exit(&layout, mac, 20, Point::new(0.0, 1400.0), Edge::Left),
            None
        );

        // 6. Leaving MacBook RIGHT (adjacent to Mac external vertical) -> None (native macOS).
        assert_eq!(
            resolve_exit(&layout, mac, 10, Point::new(1511.0, 300.0), Edge::Right),
            None
        );

        // 7. Leaving Win2 RIGHT -> Mac external vertical (0, 600).
        let t_right =
            resolve_exit(&layout, win, 2, Point::new(1919.0, 600.0), Edge::Right).unwrap();
        assert_eq!(t_right.host, mac);
        assert_eq!(t_right.display_id, 20);
        assert!((t_right.x - 0.0).abs() < 1e-6);
        assert!((t_right.y - 600.0).abs() < 1e-6);

        // 8. Leaving Win2 LEFT (to Win1, same host) -> None (native Windows).
        assert_eq!(
            resolve_exit(&layout, win, 2, Point::new(0.0, 500.0), Edge::Left),
            None
        );

        // 9. Leaving Win1 LEFT -> Host C (1919, 500).
        let t_c = resolve_exit(&layout, win, 1, Point::new(0.0, 500.0), Edge::Left).unwrap();
        assert_eq!(t_c.host, host_c);
        assert_eq!(t_c.display_id, 30);
        assert!((t_c.x - 1919.0).abs() < 1e-6);
        assert!((t_c.y - 500.0).abs() < 1e-6);
    }
}
