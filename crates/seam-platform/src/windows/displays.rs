//! Windows display enumeration, DPI scaling, physical↔logical coordinate mapping, and
//! `WM_DISPLAYCHANGE` watching.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, Once, RwLock};
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, bail, Result};
use seam_proto::DisplayInfo;
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    QDC_ONLY_ACTIVE_PATHS, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_SAVE_TO_DATABASE,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG,
};
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplayMonitors, GetMonitorInfoW, DISPLAY_DEVICEW, HDC, HMONITOR,
    MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetWindowLongPtrW, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW, SetTimer,
    SetWindowLongPtrW, TranslateMessage, EDD_GET_DEVICE_INTERFACE_NAME, GWLP_USERDATA,
    MONITORINFOF_PRIMARY, MSG, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_TIMER,
    WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};

use crate::{BlockedEdge, DisplayPosition, Displays, MoveOutcome};

const DEBOUNCE_TIMER_ID: usize = 1;
const DEBOUNCE_MS: u32 = 300;
const WATCH_CLASS_NAME: PCWSTR = w!("SeamDisplayWatchWindow");

static REGISTER_WATCH_CLASS: Once = Once::new();

/// Internal Windows display representation pairing logical [`DisplayInfo`] with physical pixel
/// bounds and Win32 device identifiers.
#[derive(Debug, Clone)]
pub(crate) struct WindowsDisplay {
    pub info: DisplayInfo,
    pub phys_left: i32,
    pub phys_top: i32,
    pub phys_right: i32,
    pub phys_bottom: i32,
    pub gdi_name: String,
    #[allow(dead_code)]
    pub device_id: String,
}

impl WindowsDisplay {
    #[inline]
    pub fn phys_width(&self) -> i32 {
        (self.phys_right - self.phys_left).max(1)
    }

    #[inline]
    pub fn phys_height(&self) -> i32 {
        (self.phys_bottom - self.phys_top).max(1)
    }

    #[inline]
    pub fn contains_phys(&self, x: i32, y: i32) -> bool {
        x >= self.phys_left && x < self.phys_right && y >= self.phys_top && y < self.phys_bottom
    }

    #[inline]
    pub fn max_local_x(&self) -> f64 {
        (f64::from(self.info.width) - 1.0).max(0.0)
    }

    #[inline]
    pub fn max_local_y(&self) -> f64 {
        (f64::from(self.info.height) - 1.0).max(0.0)
    }

    /// Map a physical point (assumed inside or clamped to this display) to display-local logical
    /// coordinates `[0.0, width - 1] x [0.0, height - 1]`.
    #[inline]
    pub fn phys_to_local(&self, px: i32, py: i32) -> (f64, f64) {
        let max_x = self.max_local_x();
        let max_y = self.max_local_y();
        let scale = f64::from(self.info.scale).max(0.25);

        let lx = if px <= self.phys_left {
            0.0
        } else if px >= self.phys_right - 1 {
            max_x
        } else {
            (f64::from(px - self.phys_left) / scale).clamp(0.0, max_x)
        };

        let ly = if py <= self.phys_top {
            0.0
        } else if py >= self.phys_bottom - 1 {
            max_y
        } else {
            (f64::from(py - self.phys_top) / scale).clamp(0.0, max_y)
        };

        (lx, ly)
    }

    /// Map display-local logical coordinates `(local_x, local_y)` to physical desktop pixels
    /// clamped inside `[phys_left, phys_right - 1] x [phys_top, phys_bottom - 1]`.
    #[inline]
    pub fn local_to_phys(&self, local_x: f64, local_y: f64) -> (i32, i32) {
        let max_lx = self.max_local_x();
        let max_ly = self.max_local_y();
        let scale = f64::from(self.info.scale).max(0.25);

        let px = if local_x <= 0.0 {
            self.phys_left
        } else if local_x >= max_lx {
            self.phys_right - 1
        } else {
            (f64::from(self.phys_left) + local_x * scale)
                .round()
                .clamp(f64::from(self.phys_left), f64::from(self.phys_right - 1)) as i32
        };

        let py = if local_y <= 0.0 {
            self.phys_top
        } else if local_y >= max_ly {
            self.phys_bottom - 1
        } else {
            (f64::from(self.phys_top) + local_y * scale)
                .round()
                .clamp(f64::from(self.phys_top), f64::from(self.phys_bottom - 1)) as i32
        };

        (px, py)
    }

    /// Physical center of this display (used for cursor parking during grab mode).
    #[inline]
    pub fn phys_center(&self) -> POINT {
        POINT {
            x: self.phys_left + self.phys_width() / 2,
            y: self.phys_top + self.phys_height() / 2,
        }
    }
}

/// Immutable snapshot of all active displays and their physical/logical geometries.
#[derive(Debug, Clone)]
pub(crate) struct DisplaySnapshot {
    pub displays: Vec<WindowsDisplay>,
}

impl DisplaySnapshot {
    pub fn display_infos(&self) -> Vec<DisplayInfo> {
        self.displays.iter().map(|d| d.info.clone()).collect()
    }

    pub fn find_by_id(&self, id: u32) -> Option<&WindowsDisplay> {
        self.displays.iter().find(|d| d.info.id == id)
    }

    pub fn primary(&self) -> Option<&WindowsDisplay> {
        self.displays
            .iter()
            .find(|d| d.info.primary)
            .or_else(|| self.displays.first())
    }

    /// Return the display with the largest physical pixel area (tie-breaking by primary, then
    /// enumeration order). Used as the grab-mode cursor park target so fast mouse flicks have the
    /// maximum possible physical pixel headroom in all directions.
    pub fn largest_or_primary(&self) -> Option<&WindowsDisplay> {
        self.displays
            .iter()
            .max_by(|a, b| {
                let area_a = i64::from(a.phys_width()) * i64::from(a.phys_height());
                let area_b = i64::from(b.phys_width()) * i64::from(b.phys_height());
                area_a
                    .cmp(&area_b)
                    .then_with(|| a.info.primary.cmp(&b.info.primary))
            })
            .or_else(|| self.primary())
    }

    pub fn find_containing_phys(&self, x: i32, y: i32) -> Option<&WindowsDisplay> {
        self.displays.iter().find(|d| d.contains_phys(x, y))
    }

    /// Clamp a physical point onto the union of active display rectangles, returning the clamped
    /// physical point and the owning display (if any displays exist).
    pub fn clamp_phys_point(&self, pt: POINT) -> (POINT, Option<&WindowsDisplay>) {
        if let Some(d) = self.find_containing_phys(pt.x, pt.y) {
            return (pt, Some(d));
        }

        let mut best: Option<(i64, POINT, &WindowsDisplay)> = None;
        for d in &self.displays {
            let cx = pt.x.clamp(d.phys_left, d.phys_right - 1);
            let cy = pt.y.clamp(d.phys_top, d.phys_bottom - 1);
            let dx = i64::from(pt.x) - i64::from(cx);
            let dy = i64::from(pt.y) - i64::from(cy);
            let dist2 = dx * dx + dy * dy;
            if best.is_none_or(|(best_d2, _, _)| dist2 < best_d2) {
                best = Some((dist2, POINT { x: cx, y: cy }, d));
            }
        }

        match best {
            Some((_, clamped, d)) => (clamped, Some(d)),
            None => (pt, None),
        }
    }

    /// Convert a physical desktop point into host logical desktop coordinates `(x, y)` plus the
    /// clamped physical point and owning display.
    pub fn phys_to_logical(&self, pt: POINT) -> (f64, f64, POINT, Option<&WindowsDisplay>) {
        let (clamped, Some(d)) = self.clamp_phys_point(pt) else {
            return (f64::from(pt.x), f64::from(pt.y), pt, None);
        };
        let (lx, ly) = d.phys_to_local(clamped.x, clamped.y);
        (
            f64::from(d.info.local_x) + lx,
            f64::from(d.info.local_y) + ly,
            clamped,
            Some(d),
        )
    }

    /// Convert a physical desktop point into `(display_id, local_x, local_y)`.
    pub fn phys_to_display_local(&self, pt: POINT) -> (u32, f64, f64) {
        let (clamped, Some(d)) = self.clamp_phys_point(pt) else {
            return (0, f64::from(pt.x), f64::from(pt.y));
        };
        let (lx, ly) = d.phys_to_local(clamped.x, clamped.y);
        (d.info.id, lx, ly)
    }

    /// Advance a logical cursor `(display_id, local_x, local_y)` by `(dx, dy)` while clamping to
    /// the exact **union** of this host's monitors (correctly handling L-shaped and staggered
    /// multi-monitor arrangements without cutting through empty bounding-box corners).
    #[allow(dead_code)]
    pub fn step_logical_cursor(
        &self,
        display_id: u32,
        x: f64,
        y: f64,
        dx: f64,
        dy: f64,
    ) -> (u32, f64, f64) {
        let outcome = self.step_logical_cursor_checked(display_id, x, y, dx, dy);
        (outcome.display_id, outcome.x, outcome.y)
    }

    /// Advance a logical cursor `(display_id, local_x, local_y)` by `(dx, dy)` while clamping to
    /// the exact **union** of this host's monitors, and report whether an **outer** edge of the
    /// display union blocked the motion.
    ///
    /// Crossing a shared edge between two monitors of this same host is NOT considered blocking.
    /// If motion hits an outer wall on one display and then slides across a shared edge onto a
    /// neighbor display, `blocked` resets so it only ever reflects an outer edge of the final
    /// display. If two outer edges block on the same display in one diagonal move, the axis with
    /// the larger blocked overflow wins.
    pub fn step_logical_cursor_checked(
        &self,
        mut display_id: u32,
        mut x: f64,
        mut y: f64,
        dx: f64,
        dy: f64,
    ) -> MoveOutcome {
        let mut rem_dx = if dx.is_finite() { dx } else { 0.0 };
        let mut rem_dy = if dy.is_finite() { dy } else { 0.0 };
        let mut blocked: Option<BlockedEdge> = None;
        let mut blocked_overflow: f64 = 0.0;

        // Ensure we start on a valid display.
        if self.find_by_id(display_id).is_none() {
            if let Some(p) = self.primary() {
                display_id = p.info.id;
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

        let max_iters = self.displays.len().max(1) + 4;
        for _ in 0..max_iters {
            let Some(cur) = self.find_by_id(display_id) else {
                break;
            };
            let max_x = cur.max_local_x();
            let max_y = cur.max_local_y();
            let cur_w = f64::from(cur.info.width);
            let cur_h = f64::from(cur.info.height);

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

            // Determine earliest boundary hit along `(x, y) -> (nx, ny)`.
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

            if hit_count == 2 && hits[1].0 < hits[0].0 {
                hits.swap(0, 1);
            }
            let (t, dir) = hits[0];

            let cross_y = (y + t * rem_dy).clamp(0.0, cur_h);
            let cross_x = (x + t * rem_dx).clamp(0.0, cur_w);
            let g_coord = match dir {
                Edge::Left | Edge::Right => f64::from(cur.info.local_y) + cross_y,
                Edge::Top | Edge::Bottom => f64::from(cur.info.local_x) + cross_x,
            };

            if let Some((neighbor, seg_min, seg_max)) = self.find_neighbor(cur, dir, g_coord) {
                let n_max_x = neighbor.max_local_x();
                let n_max_y = neighbor.max_local_y();
                let clamped_g = g_coord.clamp(seg_min, seg_max);

                // Shared edge between two displays on this host: NOT blocking.
                blocked = None;
                blocked_overflow = 0.0;

                match dir {
                    Edge::Right => {
                        let new_rem_dx = (x + rem_dx - cur_w).max(0.0);
                        let new_rem_dy = (1.0 - t) * rem_dy;
                        display_id = neighbor.info.id;
                        x = 0.0;
                        y = (clamped_g - f64::from(neighbor.info.local_y)).clamp(0.0, n_max_y);
                        rem_dx = new_rem_dx;
                        rem_dy = new_rem_dy;
                    }
                    Edge::Left => {
                        let new_rem_dx = (x + rem_dx + 1.0).min(0.0);
                        let new_rem_dy = (1.0 - t) * rem_dy;
                        display_id = neighbor.info.id;
                        x = n_max_x;
                        y = (clamped_g - f64::from(neighbor.info.local_y)).clamp(0.0, n_max_y);
                        rem_dx = new_rem_dx;
                        rem_dy = new_rem_dy;
                    }
                    Edge::Bottom => {
                        let new_rem_dx = (1.0 - t) * rem_dx;
                        let new_rem_dy = (y + rem_dy - cur_h).max(0.0);
                        display_id = neighbor.info.id;
                        x = (clamped_g - f64::from(neighbor.info.local_x)).clamp(0.0, n_max_x);
                        y = 0.0;
                        rem_dx = new_rem_dx;
                        rem_dy = new_rem_dy;
                    }
                    Edge::Top => {
                        let new_rem_dx = (1.0 - t) * rem_dx;
                        let new_rem_dy = (y + rem_dy + 1.0).min(0.0);
                        display_id = neighbor.info.id;
                        x = (clamped_g - f64::from(neighbor.info.local_x)).clamp(0.0, n_max_x);
                        y = n_max_y;
                        rem_dx = new_rem_dx;
                        rem_dy = new_rem_dy;
                    }
                }
                continue;
            }

            // Outer wall on `dir`: record blocked edge, clamp the blocked axis, and slide along
            // the free axis.
            let overflow = match dir {
                Edge::Left => (-nx).max(0.0),
                Edge::Right => (nx - max_x).max(0.0),
                Edge::Top => (-ny).max(0.0),
                Edge::Bottom => (ny - max_y).max(0.0),
            };
            if blocked.is_none() || overflow > blocked_overflow {
                blocked = Some(dir.to_blocked_edge());
                blocked_overflow = overflow;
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

    fn find_neighbor(
        &self,
        src: &WindowsDisplay,
        dir: Edge,
        g_coord: f64,
    ) -> Option<(&WindowsDisplay, f64, f64)> {
        let src_left = i64::from(src.info.local_x);
        let src_right = src_left + i64::from(src.info.width);
        let src_top = i64::from(src.info.local_y);
        let src_bottom = src_top + i64::from(src.info.height);

        let mut best: Option<(bool, &WindowsDisplay, f64, f64)> = None;
        for dst in &self.displays {
            if dst.info.id == src.info.id {
                continue;
            }
            let dst_left = i64::from(dst.info.local_x);
            let dst_right = dst_left + i64::from(dst.info.width);
            let dst_top = i64::from(dst.info.local_y);
            let dst_bottom = dst_top + i64::from(dst.info.height);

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
            if best.is_none_or(|(best_strict, _, _, _)| strict_inside && !best_strict) {
                best = Some((strict_inside, dst, seg_min, seg_max));
            }
        }

        best.map(|(_, d, a, b)| (d, a, b))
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

/// Shared display geometry cache with a lock-free atomic generation counter so the low-level
/// capture hook only refreshes its thread-local snapshot when displays actually change.
pub(crate) struct DisplayCache {
    snapshot: RwLock<Arc<DisplaySnapshot>>,
    generation: AtomicU64,
}

impl DisplayCache {
    pub fn new() -> Self {
        let initial = Arc::new(enumerate_displays());
        Self {
            snapshot: RwLock::new(initial),
            generation: AtomicU64::new(1),
        }
    }

    #[inline]
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> Arc<DisplaySnapshot> {
        self.snapshot
            .read()
            .map(|guard| Arc::clone(&guard))
            .unwrap_or_else(|poisoned| Arc::clone(&poisoned.into_inner()))
    }

    pub fn refresh(&self) -> Arc<DisplaySnapshot> {
        let fresh = Arc::new(enumerate_displays());
        match self.snapshot.write() {
            Ok(mut guard) => *guard = Arc::clone(&fresh),
            Err(poisoned) => *poisoned.into_inner() = Arc::clone(&fresh),
        }
        self.generation.fetch_add(1, Ordering::Release);
        fresh
    }
}

/// Metadata retrieved via `QueryDisplayConfig` + `DisplayConfigGetDeviceInfo`, keyed by GDI
/// device name (e.g. `\\.\DISPLAY1`).
struct DisplayConfigMeta {
    friendly_name: Option<String>,
    target_device_path: Option<String>,
}

/// Query active display paths via `QueryDisplayConfig` to obtain monitor friendly names
/// (`DISPLAYCONFIG_TARGET_DEVICE_NAME`) and stable device paths.
fn query_display_config_meta() -> HashMap<String, DisplayConfigMeta> {
    let mut map = HashMap::new();

    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO>;
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO>;

    // Retry if display topology changes between GetDisplayConfigBufferSizes and QueryDisplayConfig.
    let mut attempts = 0;
    loop {
        attempts += 1;
        // SAFETY: Output pointers are valid local u32s.
        let err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if err != ERROR_SUCCESS || path_count == 0 {
            return map;
        }

        paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];

        // SAFETY: Buffers are allocated to at least `path_count` and `mode_count` elements.
        let qerr = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if qerr == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            break;
        }
        if qerr != ERROR_INSUFFICIENT_BUFFER || attempts >= 4 {
            return map;
        }
    }

    for path in &paths {
        let mut source_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };

        // SAFETY: `source_name` header carries the exact struct size and type expected by Win32.
        let src_ok = unsafe {
            DisplayConfigGetDeviceInfo(&mut source_name.header as *mut _) == ERROR_SUCCESS.0 as i32
        };
        if !src_ok {
            continue;
        }
        let gdi_name = utf16_nul_to_string(&source_name.viewGdiDeviceName);
        if gdi_name.is_empty() {
            continue;
        }

        let mut target_name = DISPLAYCONFIG_TARGET_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };

        // SAFETY: `target_name` header carries the exact struct size and type expected by Win32.
        let tgt_ok = unsafe {
            DisplayConfigGetDeviceInfo(&mut target_name.header as *mut _) == ERROR_SUCCESS.0 as i32
        };
        if !tgt_ok {
            continue;
        }

        let friendly = utf16_nul_to_string(&target_name.monitorFriendlyDeviceName);
        let device_path = utf16_nul_to_string(&target_name.monitorDevicePath);

        map.entry(gdi_name).or_insert_with(|| DisplayConfigMeta {
            friendly_name: (!friendly.is_empty()).then_some(friendly),
            target_device_path: (!device_path.is_empty()).then_some(device_path),
        });
    }

    map
}

/// Query monitor `DeviceID` (hardware/interface path) and fallback `DeviceString` via
/// `EnumDisplayDevicesW`.
fn query_monitor_device_strings(gdi_name_wide: &[u16]) -> (Option<String>, Option<String>) {
    let mut dev = DISPLAY_DEVICEW {
        cb: size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };

    // Prefer the stable PnP device interface path (`EDD_GET_DEVICE_INTERFACE_NAME`).
    // SAFETY: `gdi_name_wide` is NUL-terminated UTF-16 and `dev.cb` is set to struct size.
    let ok_iface = unsafe {
        EnumDisplayDevicesW(
            PCWSTR(gdi_name_wide.as_ptr()),
            0,
            &mut dev,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
        .as_bool()
    };
    if ok_iface {
        let id = utf16_nul_to_string(&dev.DeviceID);
        let desc = utf16_nul_to_string(&dev.DeviceString);
        return (
            (!id.is_empty()).then_some(id),
            (!desc.is_empty()).then_some(desc),
        );
    }

    // Fallback to standard `EnumDisplayDevicesW` flags = 0 (gives `MONITOR\...`).
    dev.cb = size_of::<DISPLAY_DEVICEW>() as u32;
    // SAFETY: `gdi_name_wide` is NUL-terminated UTF-16 and `dev.cb` is set to struct size.
    let ok_std = unsafe {
        EnumDisplayDevicesW(PCWSTR(gdi_name_wide.as_ptr()), 0, &mut dev, 0).as_bool()
    };
    if ok_std {
        let id = utf16_nul_to_string(&dev.DeviceID);
        let desc = utf16_nul_to_string(&dev.DeviceString);
        return (
            (!id.is_empty()).then_some(id),
            (!desc.is_empty()).then_some(desc),
        );
    }

    (None, None)
}

struct EnumContext {
    config_meta: HashMap<String, DisplayConfigMeta>,
    displays: Vec<WindowsDisplay>,
}

/// `EnumDisplayMonitors` callback collecting monitor geometry, per-monitor DPI, stable ID, and
/// friendly name.
unsafe extern "system" fn monitor_enum_proc(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _lprect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    // SAFETY: `lparam` points to the live `EnumContext` on the stack of `enumerate_displays` for
    // the synchronous duration of `EnumDisplayMonitors`.
    let ctx = unsafe { &mut *(lparam.0 as *mut EnumContext) };

    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;

    // SAFETY: `MONITORINFOEXW` starts with `MONITORINFO` and `cbSize` identifies the extended size.
    let got_info = unsafe {
        GetMonitorInfoW(hmonitor, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>())
            .as_bool()
    };
    if !got_info {
        return BOOL(1);
    }

    let rect = info.monitorInfo.rcMonitor;
    let phys_w = (rect.right - rect.left).max(1);
    let phys_h = (rect.bottom - rect.top).max(1);
    let primary = (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;

    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    // SAFETY: `hmonitor` is a valid monitor handle supplied by `EnumDisplayMonitors`.
    let scale = match unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }
    {
        Ok(()) if dpi_x > 0 => dpi_x as f32 / 96.0,
        _ => 1.0,
    };

    let gdi_name = utf16_nul_to_string(&info.szDevice);
    let (dev_id_from_enum, dev_desc_from_enum) = query_monitor_device_strings(&info.szDevice);
    let meta = ctx.config_meta.get(&gdi_name);

    // Stable ID source priority:
    // 1. EnumDisplayDevices monitor DeviceID (PnP interface path)
    // 2. DisplayConfig target monitorDevicePath
    // 3. GDI device name (`\\.\DISPLAYn`)
    let stable_key = dev_id_from_enum
        .or_else(|| meta.and_then(|m| m.target_device_path.clone()))
        .unwrap_or_else(|| gdi_name.clone());

    // Friendly name priority:
    // 1. DisplayConfigGetDeviceInfo (`DISPLAYCONFIG_TARGET_DEVICE_NAME::monitorFriendlyDeviceName`)
    // 2. EnumDisplayDevices monitor `DeviceString`
    // 3. Cleaned GDI name (`DISPLAYn`)
    let friendly_name = meta
        .and_then(|m| m.friendly_name.clone())
        .or(dev_desc_from_enum)
        .unwrap_or_else(|| {
            gdi_name
                .strip_prefix(r"\\.\")
                .unwrap_or(&gdi_name)
                .to_string()
        });

    let width = (f64::from(phys_w) / f64::from(scale)).round().max(1.0) as u32;
    let height = (f64::from(phys_h) / f64::from(scale)).round().max(1.0) as u32;

    ctx.displays.push(WindowsDisplay {
        info: DisplayInfo {
            id: fnv1a_32(&stable_key),
            name: friendly_name,
            local_x: 0,
            local_y: 0,
            width,
            height,
            scale,
            primary,
        },
        phys_left: rect.left,
        phys_top: rect.top,
        phys_right: rect.right,
        phys_bottom: rect.bottom,
        gdi_name,
        device_id: stable_key,
    });

    BOOL(1)
}

/// Enumerate all active Windows monitors and compute their consistent logical desktop layout.
pub(crate) fn enumerate_displays() -> DisplaySnapshot {
    super::init_process();

    let mut ctx = EnumContext {
        config_meta: query_display_config_meta(),
        displays: Vec::new(),
    };

    // SAFETY: `monitor_enum_proc` reads/writes `ctx` synchronously during `EnumDisplayMonitors`.
    let _ = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(monitor_enum_proc),
            LPARAM((&mut ctx as *mut EnumContext) as isize),
        )
    };

    // Sort deterministically: primary first, then by GDI name, so ID collision resolution and
    // display list order are stable across calls.
    ctx.displays.sort_by(|a, b| {
        b.info
            .primary
            .cmp(&a.info.primary)
            .then_with(|| a.gdi_name.cmp(&b.gdi_name))
    });

    // Guard against the extremely unlikely case of a 32-bit FNV-1a collision across monitors.
    let mut used_ids = HashSet::with_capacity(ctx.displays.len());
    for d in &mut ctx.displays {
        while d.info.id == 0 || !used_ids.insert(d.info.id) {
            d.info.id = d.info.id.wrapping_add(1);
        }
    }

    compute_logical_layout(&mut ctx.displays);

    DisplaySnapshot {
        displays: ctx.displays,
    }
}

/// Compute consistent logical `(local_x, local_y)` coordinates for all monitors.
///
/// When every monitor shares the same DPI scale `s`, this matches `round(phys / s)` identically.
/// When monitors have mixed DPI scales (e.g., 4K @ 200% beside 1080p @ 100%), anchoring the
/// primary monitor at `(0, 0)` and placing adjacent monitors flush along their shared edges
/// prevents artificial logical gaps or overlaps that would break edge crossing in `seam-core`.
pub(crate) fn compute_logical_layout(displays: &mut [WindowsDisplay]) {
    if displays.is_empty() {
        return;
    }

    // Recompute logical width/height in case callers construct synthetic test displays.
    for d in displays.iter_mut() {
        let scale = f64::from(d.info.scale).max(0.25);
        d.info.width = (f64::from(d.phys_width()) / scale).round().max(1.0) as u32;
        d.info.height = (f64::from(d.phys_height()) / scale).round().max(1.0) as u32;
    }

    let primary_idx = displays
        .iter()
        .position(|d| d.info.primary)
        .unwrap_or(0);

    // Follow touching edges even at uniform fractional DPI. Rounding each absolute origin
    // independently can put the third monitor one DIP inside its neighbor.
    let n = displays.len();
    let mut placed = vec![false; n];
    let mut queue = VecDeque::new();

    displays[primary_idx].info.local_x = 0;
    displays[primary_idx].info.local_y = 0;
    placed[primary_idx] = true;
    queue.push_back(primary_idx);

    while let Some(a_idx) = queue.pop_front() {
        let a_phys_l = displays[a_idx].phys_left;
        let a_phys_r = displays[a_idx].phys_right;
        let a_phys_t = displays[a_idx].phys_top;
        let a_phys_b = displays[a_idx].phys_bottom;
        let a_lx = displays[a_idx].info.local_x;
        let a_ly = displays[a_idx].info.local_y;
        let a_lw = displays[a_idx].info.width as i32;
        let a_lh = displays[a_idx].info.height as i32;
        let a_scale = f64::from(displays[a_idx].info.scale).max(0.25);

        for b_idx in 0..n {
            if placed[b_idx] {
                continue;
            }
            let b_phys_l = displays[b_idx].phys_left;
            let b_phys_r = displays[b_idx].phys_right;
            let b_phys_t = displays[b_idx].phys_top;
            let b_phys_b = displays[b_idx].phys_bottom;
            let b_lw = displays[b_idx].info.width as i32;
            let b_lh = displays[b_idx].info.height as i32;

            let v_overlap = a_phys_t.max(b_phys_t) < a_phys_b.min(b_phys_b);
            let h_overlap = a_phys_l.max(b_phys_l) < a_phys_r.min(b_phys_r);

            let pos = if b_phys_l == a_phys_r && v_overlap {
                // B is immediately to the right of A.
                let ly = align_axis(
                    a_ly, a_lh, b_lh, a_phys_t, a_phys_b, b_phys_t, b_phys_b, a_scale,
                );
                Some((a_lx + a_lw, ly))
            } else if b_phys_r == a_phys_l && v_overlap {
                // B is immediately to the left of A.
                let ly = align_axis(
                    a_ly, a_lh, b_lh, a_phys_t, a_phys_b, b_phys_t, b_phys_b, a_scale,
                );
                Some((a_lx - b_lw, ly))
            } else if b_phys_t == a_phys_b && h_overlap {
                // B is immediately below A.
                let lx = align_axis(
                    a_lx, a_lw, b_lw, a_phys_l, a_phys_r, b_phys_l, b_phys_r, a_scale,
                );
                Some((lx, a_ly + a_lh))
            } else if b_phys_b == a_phys_t && h_overlap {
                // B is immediately above A.
                let lx = align_axis(
                    a_lx, a_lw, b_lw, a_phys_l, a_phys_r, b_phys_l, b_phys_r, a_scale,
                );
                Some((lx, a_ly - b_lh))
            } else {
                None
            };

            if let Some((lx, ly)) = pos {
                displays[b_idx].info.local_x = lx;
                displays[b_idx].info.local_y = ly;
                placed[b_idx] = true;
                queue.push_back(b_idx);
            }
        }
    }

    // Fallback for any disconnected display (should not occur on Windows).
    let p_left = displays[primary_idx].phys_left;
    let p_top = displays[primary_idx].phys_top;
    for (idx, d) in displays.iter_mut().enumerate() {
        if !placed[idx] {
            let scale = f64::from(d.info.scale).max(0.25);
            d.info.local_x = (f64::from(d.phys_left - p_left) / scale).round() as i32;
            d.info.local_y = (f64::from(d.phys_top - p_top) / scale).round() as i32;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn align_axis(
    a_pos: i32,
    a_len: i32,
    b_len: i32,
    a_phys_start: i32,
    a_phys_end: i32,
    b_phys_start: i32,
    b_phys_end: i32,
    a_scale: f64,
) -> i32 {
    if b_phys_start == a_phys_start {
        a_pos
    } else if b_phys_end == a_phys_end {
        a_pos + a_len - b_len
    } else {
        a_pos + (f64::from(b_phys_start - a_phys_start) / a_scale).round() as i32
    }
}

/// Deterministic 32-bit FNV-1a hash (stable across process restarts and Rust versions).
pub(crate) fn fnv1a_32(s: &str) -> u32 {
    const OFFSET_BASIS: u32 = 0x811C_9DC5;
    const PRIME: u32 = 0x0100_0193;
    let mut hash = OFFSET_BASIS;
    for b in s.as_bytes() {
        hash ^= u32::from(*b);
        hash = hash.wrapping_mul(PRIME);
    }
    if hash == 0 {
        1
    } else {
        hash
    }
}

fn utf16_nul_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

/// Per-window state owned by the display watcher window (freed on `WM_DESTROY`).
struct WatchWindowState {
    cache: Arc<DisplayCache>,
    callback: Box<dyn Fn() + Send>,
}

unsafe extern "system" fn watch_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            // Debounce rapid bursts of display change notifications (300 ms).
            // SAFETY: `hwnd` is our valid watcher window; `SetTimer` resets an existing timer id.
            let _ = unsafe { SetTimer(Some(hwnd), DEBOUNCE_TIMER_ID, DEBOUNCE_MS, None) };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == DEBOUNCE_TIMER_ID => {
            // SAFETY: `hwnd` is our valid watcher window.
            let _ = unsafe { KillTimer(Some(hwnd), DEBOUNCE_TIMER_ID) };
            // SAFETY: `GWLP_USERDATA` holds the raw pointer stored during window setup until
            // `WM_DESTROY` reclaims it.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WatchWindowState;
            if !ptr.is_null() {
                let state = unsafe { &*ptr };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    state.cache.refresh();
                    (state.callback)();
                }));
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: `hwnd` is our valid watcher window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Reclaim `Box<WatchWindowState>` stored in `GWLP_USERDATA` and clear slot.
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut WatchWindowState;
            if !ptr.is_null() {
                unsafe {
                    drop(Box::from_raw(ptr));
                }
            }
            // SAFETY: Terminates the watcher thread's `GetMessageW` loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => {
            // SAFETY: Standard Win32 default message processing.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

struct DisplayWatcher {
    hwnd_raw: isize,
    thread: Option<JoinHandle<()>>,
}

impl DisplayWatcher {
    fn spawn(cache: Arc<DisplayCache>, cb: Box<dyn Fn() + Send>) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<Option<isize>>(1);

        let handle = thread::Builder::new()
            .name("seam-display-watch".into())
            .spawn(move || {
                // SAFETY: `GetModuleHandleW(None)` returns the current executable module handle.
                let hinstance = unsafe { GetModuleHandleW(None) }.ok();

                REGISTER_WATCH_CLASS.call_once(|| {
                    let wc = WNDCLASSW {
                        lpfnWndProc: Some(watch_wnd_proc),
                        hInstance: hinstance.map(Into::into).unwrap_or_default(),
                        lpszClassName: WATCH_CLASS_NAME,
                        ..Default::default()
                    };
                    // SAFETY: `wc` has valid static class name and `watch_wnd_proc` function ptr.
                    unsafe {
                        RegisterClassW(&wc);
                    }
                });

                // Note: We deliberately create an unshown, zero-sized top-level tool window
                // (parent `None`, NOT `HWND_MESSAGE`) because Win32 does not deliver broadcast
                // `WM_DISPLAYCHANGE` messages to `HWND_MESSAGE` message-only windows.
                // SAFETY: Valid registered class name and window parameters.
                let hwnd = match unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        WATCH_CLASS_NAME,
                        w!("SeamDisplayWatch"),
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
                    Ok(h) => h,
                    Err(err) => {
                        tracing::error!(error = %err, "Failed to create hidden display watcher window");
                        let _ = tx.send(None);
                        return;
                    }
                };

                let state = Box::new(WatchWindowState {
                    cache,
                    callback: cb,
                });
                let state_ptr = Box::into_raw(state);
                // SAFETY: `hwnd` is newly created and owned by this thread; `WM_DESTROY` reclaims
                // `state_ptr`.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                }

                let _ = tx.send(Some(hwnd.0 as isize));

                let mut msg = MSG::default();
                // SAFETY: Standard Win32 message pump for this thread.
                while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            })
            .ok()?;

        match rx.recv().ok().flatten() {
            Some(hwnd_raw) => Some(Self {
                hwnd_raw,
                thread: Some(handle),
            }),
            None => {
                let _ = handle.join();
                None
            }
        }
    }

    fn stop(&mut self) {
        if self.hwnd_raw != 0 {
            let hwnd = HWND(self.hwnd_raw as *mut c_void);
            // SAFETY: Posting `WM_CLOSE` to our watcher window is thread-safe and triggers
            // `DestroyWindow` + `PostQuitMessage` on the owning thread.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            self.hwnd_raw = 0;
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DisplayWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Windows implementation of [`Displays`].
pub(crate) struct WindowsDisplays {
    cache: Arc<DisplayCache>,
    watcher: Mutex<Option<DisplayWatcher>>,
}

impl WindowsDisplays {
    pub fn new(cache: Arc<DisplayCache>) -> Self {
        Self {
            cache,
            watcher: Mutex::new(None),
        }
    }
}

/// Convert desired logical (DIP) display positions into physical pixel origins for Win32
/// `SetDisplayConfig` source modes, keeping the primary monitor anchored at `(0, 0)`.
///
/// Uses BFS outward from the primary monitor along logically touching edges so monitors with
/// different per-monitor DPI scales (or fractional scales like 125%/150%) remain exactly
/// pixel-flush with zero 1px rounding gaps or overlaps.
pub(crate) fn compute_physical_positions(
    displays: &[WindowsDisplay],
    desired: &[DisplayPosition],
) -> Result<HashMap<u32, (i32, i32)>> {
    if displays.len() != desired.len() {
        bail!("active Windows displays changed before Apply");
    }
    if displays.is_empty() {
        return Ok(HashMap::new());
    }

    let mut desired_map: HashMap<u32, (i32, i32)> = HashMap::with_capacity(desired.len());
    for pos in desired {
        if !displays.iter().any(|d| d.info.id == pos.display_id) {
            bail!(
                "unknown display id {} in arrangement request",
                pos.display_id
            );
        }
        if desired_map.insert(pos.display_id, (pos.local_x, pos.local_y)).is_some() {
            bail!("duplicate display id {} in arrangement request", pos.display_id);
        }
    }

    let primary_idx = displays
        .iter()
        .position(|d| d.info.primary)
        .unwrap_or(0);
    let primary_id = displays[primary_idx].info.id;

    // Build normalized logical rects for all displays (primary anchored at (0, 0)).
    let (p_lx, p_ly) = desired_map
        .get(&primary_id)
        .copied()
        .unwrap_or((displays[primary_idx].info.local_x, displays[primary_idx].info.local_y));

    struct LogicalSpec {
        id: u32,
        lx: i32,
        ly: i32,
        lw: i32,
        lh: i32,
        phys_w: i32,
        phys_h: i32,
        scale: f64,
    }

    let specs: Vec<LogicalSpec> = displays
        .iter()
        .map(|d| {
            let (raw_x, raw_y) = desired_map
                .get(&d.info.id)
                .copied()
                .unwrap_or((d.info.local_x, d.info.local_y));
            LogicalSpec {
                id: d.info.id,
                lx: raw_x.saturating_sub(p_lx),
                ly: raw_y.saturating_sub(p_ly),
                lw: d.info.width.max(1) as i32,
                lh: d.info.height.max(1) as i32,
                phys_w: d.phys_width(),
                phys_h: d.phys_height(),
                scale: f64::from(d.info.scale).max(0.25),
            }
        })
        .collect();

    let n = specs.len();
    let mut placed = vec![false; n];
    let mut phys_pos = vec![(0i32, 0i32); n];
    let mut queue = VecDeque::new();

    phys_pos[primary_idx] = (0, 0);
    placed[primary_idx] = true;
    queue.push_back(primary_idx);

    while let Some(a_idx) = queue.pop_front() {
        let a = &specs[a_idx];
        let (a_px, a_py) = phys_pos[a_idx];

        for (b_idx, b) in specs.iter().enumerate() {
            if placed[b_idx] {
                continue;
            }
            let v_overlap = a.ly.max(b.ly) < (a.ly + a.lh).min(b.ly + b.lh);
            let h_overlap = a.lx.max(b.lx) < (a.lx + a.lw).min(b.lx + b.lw);

            let pos = if b.lx == a.lx + a.lw && v_overlap {
                // B is immediately to the right of A.
                let py = align_phys_axis(a_py, a.phys_h, b.phys_h, a.ly, a.lh, b.ly, b.lh, a.scale);
                Some((a_px + a.phys_w, py))
            } else if b.lx + b.lw == a.lx && v_overlap {
                // B is immediately to the left of A.
                let py = align_phys_axis(a_py, a.phys_h, b.phys_h, a.ly, a.lh, b.ly, b.lh, a.scale);
                Some((a_px - b.phys_w, py))
            } else if b.ly == a.ly + a.lh && h_overlap {
                // B is immediately below A.
                let px = align_phys_axis(a_px, a.phys_w, b.phys_w, a.lx, a.lw, b.lx, b.lw, a.scale);
                Some((px, a_py + a.phys_h))
            } else if b.ly + b.lh == a.ly && h_overlap {
                // B is immediately above A.
                let px = align_phys_axis(a_px, a.phys_w, b.phys_w, a.lx, a.lw, b.lx, b.lw, a.scale);
                Some((px, a_py - b.phys_h))
            } else {
                None
            };

            if let Some(p) = pos {
                phys_pos[b_idx] = p;
                placed[b_idx] = true;
                queue.push_back(b_idx);
            }
        }
    }

    if placed.contains(&false) {
        bail!("Windows display arrangement is disconnected");
    }

    // Verify the resulting physical rectangles do not overlap.
    for i in 0..n {
        let (ax, ay) = phys_pos[i];
        let ar = ax + specs[i].phys_w;
        let ab = ay + specs[i].phys_h;
        for j in (i + 1)..n {
            let (bx, by) = phys_pos[j];
            let br = bx + specs[j].phys_w;
            let bb = by + specs[j].phys_h;
            if ax < br && bx < ar && ay < bb && by < ab {
                bail!(
                    "computed physical display positions overlap between display {} and {}",
                    specs[i].id,
                    specs[j].id
                );
            }
        }
    }

    let mut out = HashMap::with_capacity(n);
    for (idx, s) in specs.iter().enumerate() {
        out.insert(s.id, phys_pos[idx]);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn align_phys_axis(
    a_phys_pos: i32,
    a_phys_len: i32,
    b_phys_len: i32,
    a_log_start: i32,
    a_log_len: i32,
    b_log_start: i32,
    b_log_len: i32,
    a_scale: f64,
) -> i32 {
    if b_log_start == a_log_start {
        a_phys_pos
    } else if b_log_start + b_log_len == a_log_start + a_log_len {
        a_phys_pos + a_phys_len - b_phys_len
    } else {
        let raw = a_phys_pos + (f64::from(b_log_start - a_log_start) * a_scale).round() as i32;
        let min_pos = a_phys_pos - b_phys_len + 1;
        let max_pos = a_phys_pos + a_phys_len - 1;
        raw.clamp(min_pos, max_pos)
    }
}

/// Apply new physical source-mode positions to active Windows displays via
/// `QueryDisplayConfig` + `SetDisplayConfig`.
fn apply_windows_display_config(gdi_positions: &HashMap<String, (i32, i32)>) -> Result<()> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let mut paths: Vec<DISPLAYCONFIG_PATH_INFO>;
    let mut modes: Vec<DISPLAYCONFIG_MODE_INFO>;

    let mut attempts = 0;
    loop {
        attempts += 1;
        // SAFETY: Output pointers are valid local u32s.
        let err = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if err != ERROR_SUCCESS {
            return Err(anyhow!(
                "GetDisplayConfigBufferSizes failed with Win32 error {}",
                err.0
            ));
        }
        if path_count == 0 {
            bail!("no active Windows display paths during Apply");
        }

        paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];

        // SAFETY: Buffers are sized to `path_count` and `mode_count`.
        let qerr = unsafe {
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                None,
            )
        };
        if qerr == ERROR_SUCCESS {
            paths.truncate(path_count as usize);
            modes.truncate(mode_count as usize);
            break;
        }
        if qerr != ERROR_INSUFFICIENT_BUFFER || attempts >= 4 {
            return Err(anyhow!(
                "QueryDisplayConfig failed with Win32 error {}",
                qerr.0
            ));
        }
    }

    let mut updated = HashSet::new();
    for path in &paths {
        let mut source_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // SAFETY: Header size and type match `DISPLAYCONFIG_SOURCE_DEVICE_NAME`.
        let src_ok = unsafe {
            DisplayConfigGetDeviceInfo(&mut source_name.header as *mut _) == ERROR_SUCCESS.0 as i32
        };
        if !src_ok {
            bail!("could not identify an active Windows display source");
        }
        let gdi_name = utf16_nul_to_string(&source_name.viewGdiDeviceName);
        let Some(&(px, py)) = gdi_positions.get(&gdi_name) else {
            bail!("active Windows display sources changed during Apply");
        };

        // SAFETY: Reading the union `modeInfoIdx` for an active path returned by `QueryDisplayConfig`.
        let mode_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        if mode_idx < modes.len() && modes[mode_idx].infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
        {
            modes[mode_idx].Anonymous.sourceMode.position = POINTL { x: px, y: py };
            updated.insert(gdi_name);
        } else {
            bail!("missing active source mode for {gdi_name}");
        }
    }

    if updated.len() != gdi_positions.len() {
        bail!("active Windows display sources changed during Apply");
    }

    let flags = SDC_APPLY
        | SDC_USE_SUPPLIED_DISPLAY_CONFIG
        | SDC_SAVE_TO_DATABASE
        | SDC_ALLOW_CHANGES;
    // SAFETY: `paths` and `modes` are valid buffers from `QueryDisplayConfig` with updated source
    // mode positions.
    let rc = unsafe { SetDisplayConfig(Some(&paths), Some(&modes), flags) };
    if rc != ERROR_SUCCESS.0 as i32 {
        return Err(anyhow!("SetDisplayConfig failed with Win32 error {rc}"));
    }
    Ok(())
}

impl Displays for WindowsDisplays {
    fn list(&self) -> Vec<DisplayInfo> {
        self.cache.refresh().display_infos()
    }

    fn watch(&self, cb: Box<dyn Fn() + Send>) {
        let mut guard = self
            .watcher
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(mut old) = guard.take() {
            old.stop();
        }
        *guard = DisplayWatcher::spawn(Arc::clone(&self.cache), cb);
    }

    fn apply_arrangement(&self, positions: &[DisplayPosition]) -> Result<()> {
        let snap = self.cache.refresh();
        let phys_by_id = compute_physical_positions(&snap.displays, positions)?;
        if phys_by_id.len() <= 1 {
            return Ok(());
        }
        let mut gdi_positions = HashMap::with_capacity(phys_by_id.len());
        for d in &snap.displays {
            if let Some(&pos) = phys_by_id.get(&d.info.id) {
                gdi_positions.insert(d.gdi_name.clone(), pos);
            }
        }
        apply_windows_display_config(&gdi_positions)?;
        self.cache.refresh();
        Ok(())
    }

    fn cue_surface(&self) -> Option<Box<dyn crate::CueSurface>> {
        Some(Box::new(super::cue::WindowsCueSurface::new(Arc::clone(&self.cache))))
    }
}

impl Drop for WindowsDisplays {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.watcher.lock() {
            if let Some(mut watcher) = guard.take() {
                watcher.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_disp(
        id: u32,
        phys_left: i32,
        phys_top: i32,
        phys_w: i32,
        phys_h: i32,
        scale: f32,
        primary: bool,
    ) -> WindowsDisplay {
        WindowsDisplay {
            info: DisplayInfo {
                id,
                name: format!("Monitor {id}"),
                local_x: 0,
                local_y: 0,
                width: 0,
                height: 0,
                scale,
                primary,
            },
            phys_left,
            phys_top,
            phys_right: phys_left + phys_w,
            phys_bottom: phys_top + phys_h,
            gdi_name: format!(r"\\.\DISPLAY{id}"),
            device_id: format!("DEV_{id}"),
        }
    }

    #[test]
    fn mixed_dpi_layout_stays_flush_without_gaps_or_overlaps() {
        // Primary: 4K @ 200% (3840x2160 phys -> 1920x1080 logical)
        // Secondary to right: 1080p @ 100% (1920x1080 phys -> 1920x1080 logical)
        let mut disps = vec![
            mk_disp(1, 0, 0, 3840, 2160, 2.0, true),
            mk_disp(2, 3840, 0, 1920, 1080, 1.0, false),
        ];
        compute_logical_layout(&mut disps);

        assert_eq!(disps[0].info.local_x, 0);
        assert_eq!(disps[0].info.local_y, 0);
        assert_eq!((disps[0].info.width, disps[0].info.height), (1920, 1080));

        assert_eq!(disps[1].info.local_x, 1920);
        assert_eq!(disps[1].info.local_y, 0);
        assert_eq!((disps[1].info.width, disps[1].info.height), (1920, 1080));
    }

    #[test]
    fn mixed_dpi_left_monitor_no_overlap() {
        // Primary: 1080p @ 100% at (0, 0)
        // Left monitor: 4K @ 200% at (-3840, 0) -> logical (-1920, 0), 1920x1080
        let mut disps = vec![
            mk_disp(1, 0, 0, 1920, 1080, 1.0, true),
            mk_disp(2, -3840, 0, 3840, 2160, 2.0, false),
        ];
        compute_logical_layout(&mut disps);

        assert_eq!(disps[0].info.local_x, 0);
        assert_eq!(disps[1].info.local_x, -1920);
        assert_eq!(disps[1].info.width, 1920);
    }

    #[test]
    fn l_shaped_union_clamping_blocks_empty_quadrant() {
        // L-shape:
        // D1: [0..1920, 0..1080]
        // D2: [1920..3840, 0..1080]
        // D3: [0..1920, 1080..2160]
        // Quadrant [1920..3840, 1080..2160] is EMPTY.
        let mut disps = vec![
            mk_disp(1, 0, 0, 1920, 1080, 1.0, true),
            mk_disp(2, 1920, 0, 1920, 1080, 1.0, false),
            mk_disp(3, 0, 1080, 1920, 1080, 1.0, false),
        ];
        compute_logical_layout(&mut disps);
        let snap = DisplaySnapshot { displays: disps };

        // On D2 near bottom: moving down+right must clamp Y at 1079 and still slide X right.
        let (id, x, y) = snap.step_logical_cursor(2, 100.0, 1070.0, 50.0, 100.0);
        assert_eq!(id, 2);
        assert!((x - 150.0).abs() < 1e-6);
        assert!((y - 1079.0).abs() < 1e-6);

        // On D3 near right edge: moving right+down must clamp X at 1919 and still slide Y down.
        let (id, x, y) = snap.step_logical_cursor(3, 1910.0, 100.0, 100.0, 40.0);
        assert_eq!(id, 3);
        assert!((x - 1919.0).abs() < 1e-6);
        assert!((y - 140.0).abs() < 1e-6);

        // Crossing from D1 right onto D2 works seamlessly.
        let (id, x, y) = snap.step_logical_cursor(1, 1910.0, 500.0, 30.0, 0.0);
        assert_eq!(id, 2);
        assert!((x - 20.0).abs() < 1e-6);
        assert!((y - 500.0).abs() < 1e-6);

        // Crossing from D1 down onto D3 works seamlessly.
        let (id, x, y) = snap.step_logical_cursor(1, 500.0, 1070.0, 0.0, 30.0);
        assert_eq!(id, 3);
        assert!((x - 500.0).abs() < 1e-6);
        assert!((y - 20.0).abs() < 1e-6);
    }

    #[test]
    fn phys_right_edge_maps_exactly_to_max_logical_even_under_fractional_dpi() {
        let mut disps = vec![mk_disp(1, 0, 0, 1367, 769, 1.25, true)];
        compute_logical_layout(&mut disps);
        let d = &disps[0];
        let (lx, ly) = d.phys_to_local(d.phys_right - 1, d.phys_bottom - 1);
        assert_eq!(lx, d.max_local_x());
        assert_eq!(ly, d.max_local_y());
    }

    #[test]
    fn fnv1a_is_deterministic_and_nonzero() {
        let a = fnv1a_32(r"\\?\DISPLAY#DELA15B#5&1234#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}");
        let b = fnv1a_32(r"\\?\DISPLAY#DELA15B#5&1234#{e6f07b5f-ee97-4a90-b076-33f57bf4eaa7}");
        let c = fnv1a_32(r"\\.\DISPLAY2");
        assert_eq!(a, b);
        assert_ne!(a, 0);
        assert_ne!(a, c);
    }

    #[test]
    fn largest_or_primary_prefers_largest_physical_area_and_breaks_ties_by_primary() {
        let mut disps = vec![
            mk_disp(1, 0, 0, 1920, 1080, 1.0, true),
            mk_disp(2, 1920, 0, 3840, 2160, 2.0, false),
        ];
        compute_logical_layout(&mut disps);
        let snap = DisplaySnapshot { displays: disps };
        assert_eq!(snap.largest_or_primary().unwrap().info.id, 2);

        let mut tied = vec![
            mk_disp(10, -1920, 0, 1920, 1080, 1.0, false),
            mk_disp(20, 0, 0, 1920, 1080, 1.0, true),
        ];
        compute_logical_layout(&mut tied);
        let snap_tied = DisplaySnapshot { displays: tied };
        assert_eq!(snap_tied.largest_or_primary().unwrap().info.id, 20);
    }

    #[test]
    fn step_logical_cursor_checked_reports_only_outer_edges() {
        // Two side-by-side 1080p monitors: D1 [0..1920, 0..1080], D2 [1920..3840, 0..1080].
        let mut disps = vec![
            mk_disp(1, 0, 0, 1920, 1080, 1.0, true),
            mk_disp(2, 1920, 0, 1920, 1080, 1.0, false),
        ];
        compute_logical_layout(&mut disps);
        let snap = DisplaySnapshot { displays: disps };

        // Interior move: not blocked.
        let out = snap.step_logical_cursor_checked(1, 500.0, 500.0, 100.0, -50.0);
        assert_eq!(
            out,
            MoveOutcome {
                display_id: 1,
                x: 600.0,
                y: 450.0,
                blocked: None,
            }
        );

        // Landing exactly on an outer edge without pushing past: not blocked.
        let exact = snap.step_logical_cursor_checked(1, 10.0, 500.0, -10.0, 0.0);
        assert_eq!(exact.x, 0.0);
        assert_eq!(exact.blocked, None);

        // Pushing past Left outer edge of D1: blocked Left.
        let left = snap.step_logical_cursor_checked(1, 10.0, 500.0, -25.0, 0.0);
        assert_eq!(left.display_id, 1);
        assert_eq!(left.x, 0.0);
        assert_eq!(left.blocked, Some(BlockedEdge::Left));

        // Pushing from already at Top outer edge of D1: blocked Top.
        let top = snap.step_logical_cursor_checked(1, 500.0, 0.0, 0.0, -1.0);
        assert_eq!(top.display_id, 1);
        assert_eq!(top.y, 0.0);
        assert_eq!(top.blocked, Some(BlockedEdge::Top));

        // Crossing shared edge D1 -> D2 (both tiny and large deltas): NOT blocked.
        let cross_small = snap.step_logical_cursor_checked(1, 1919.0, 500.0, 0.5, 0.0);
        assert_eq!(cross_small.display_id, 2);
        assert_eq!(cross_small.x, 0.0);
        assert_eq!(cross_small.blocked, None);

        let cross_large = snap.step_logical_cursor_checked(1, 1910.0, 500.0, 40.0, 0.0);
        assert_eq!(cross_large.display_id, 2);
        assert!((cross_large.x - 30.0).abs() < 1e-6);
        assert_eq!(cross_large.blocked, None);

        // Crossing shared edge D2 -> D1: NOT blocked.
        let cross_back = snap.step_logical_cursor_checked(2, 5.0, 500.0, -20.0, 0.0);
        assert_eq!(cross_back.display_id, 1);
        assert_eq!(cross_back.blocked, None);

        // Huge delta crossing D1 -> D2 AND slamming into D2's outer Right edge: blocked Right on D2.
        let slam = snap.step_logical_cursor_checked(1, 1900.0, 500.0, 2500.0, 0.0);
        assert_eq!(slam.display_id, 2);
        assert_eq!(slam.x, 1919.0);
        assert_eq!(slam.blocked, Some(BlockedEdge::Right));
    }

    #[test]
    fn step_logical_cursor_checked_l_shape_and_diagonal_corner_precedence() {
        // L-shape:
        // D1: [0..1920, 0..1080]
        // D2: [1920..3840, 0..1080]
        // D3: [0..1920, 1080..2160]
        let mut disps = vec![
            mk_disp(1, 0, 0, 1920, 1080, 1.0, true),
            mk_disp(2, 1920, 0, 1920, 1080, 1.0, false),
            mk_disp(3, 0, 1080, 1920, 1080, 1.0, false),
        ];
        compute_logical_layout(&mut disps);
        let snap = DisplaySnapshot { displays: disps };

        // On D2 near bottom: empty quadrant below is an outer Bottom edge.
        let notch_b = snap.step_logical_cursor_checked(2, 100.0, 1070.0, 50.0, 100.0);
        assert_eq!(notch_b.display_id, 2);
        assert!((notch_b.x - 150.0).abs() < 1e-6);
        assert!((notch_b.y - 1079.0).abs() < 1e-6);
        assert_eq!(notch_b.blocked, Some(BlockedEdge::Bottom));

        // On D3 near right edge: empty quadrant to right is an outer Right edge.
        let notch_r = snap.step_logical_cursor_checked(3, 1910.0, 100.0, 100.0, 40.0);
        assert_eq!(notch_r.display_id, 3);
        assert!((notch_r.x - 1919.0).abs() < 1e-6);
        assert!((notch_r.y - 140.0).abs() < 1e-6);
        assert_eq!(notch_r.blocked, Some(BlockedEdge::Right));

        // Diagonal move from D2 crossing Left onto D1 then Down onto D3: zero outer walls hit.
        let cross_two = snap.step_logical_cursor_checked(2, 5.0, 1075.0, -30.0, 20.0);
        assert_eq!(cross_two.display_id, 3);
        assert_eq!(cross_two.blocked, None);

        // Hit D2's outer bottom edge FIRST (t_bottom=0.1 < t_left=0.333), then slide left across
        // the shared edge onto D1: crossing onto D1 clears D2's blocked bottom edge so the outcome
        // on D1 is not falsely blocked.
        let slide_cross = snap.step_logical_cursor_checked(2, 10.0, 1078.0, -30.0, 20.0);
        assert_eq!(slide_cross.display_id, 1);
        assert_eq!(slide_cross.blocked, None);

        // Diagonal push into outer corner picks the dominant blocked overflow axis.
        let right_dom = snap.step_logical_cursor_checked(2, 1915.0, 0.0, 20.0, -0.5);
        assert_eq!(right_dom.display_id, 2);
        assert_eq!(right_dom.x, 1919.0);
        assert_eq!(right_dom.y, 0.0);
        assert_eq!(right_dom.blocked, Some(BlockedEdge::Right));

        let top_dom = snap.step_logical_cursor_checked(2, 1919.0, 2.0, 0.5, -20.0);
        assert_eq!(top_dom.display_id, 2);
        assert_eq!(top_dom.x, 1919.0);
        assert_eq!(top_dom.y, 0.0);
        assert_eq!(top_dom.blocked, Some(BlockedEdge::Top));

        // Non-finite deltas never produce NaN and never report blocked.
        let nan_out = snap.step_logical_cursor_checked(1, 100.0, 100.0, f64::NAN, f64::INFINITY);
        assert_eq!(nan_out.display_id, 1);
        assert_eq!(nan_out.x, 100.0);
        assert_eq!(nan_out.y, 100.0);
        assert_eq!(nan_out.blocked, None);
    }

    #[test]
    fn compute_physical_positions_handles_uniform_fractional_and_mixed_dpi() {
        // 1. Mixed DPI: 4K @ 200% (3840x2160 -> 1920x1080 logical) + 1080p @ 100% (1920x1080).
        //    Desired: move secondary BELOW primary (right-aligned) instead of to the right.
        let mut mixed = vec![
            mk_disp(1, 0, 0, 3840, 2160, 2.0, true),
            mk_disp(2, 3840, 0, 1920, 1080, 1.0, false),
        ];
        compute_logical_layout(&mut mixed);
        let desired = vec![
            DisplayPosition {
                display_id: 1,
                local_x: 100,
                local_y: 200,
            },
            DisplayPosition {
                display_id: 2,
                local_x: 100,
                local_y: 200 + 1080,
            },
        ];
        let phys = compute_physical_positions(&mixed, &desired).unwrap();
        // Primary stays normalized at (0, 0); secondary sits flush at y = 2160 (primary's phys_h), x = 0.
        assert_eq!(phys[&1], (0, 0));
        assert_eq!(phys[&2], (0, 2160));

        // 2. Fractional DPI (150%): 2560x1440 -> 1707x960 logical. Placing side-by-side must be
        //    exact phys_x = 2560 (no 1px rounding gap from 1707 * 1.5 = 2560.5 -> 2561!).
        let mut frac = vec![
            mk_disp(1, 0, 0, 2560, 1440, 1.5, true),
            mk_disp(2, 2560, 0, 2560, 1440, 1.5, false),
        ];
        compute_logical_layout(&mut frac);
        assert_eq!(frac[0].info.width, 1707);
        let desired_left = vec![
            DisplayPosition {
                display_id: 1,
                local_x: 0,
                local_y: 0,
            },
            DisplayPosition {
                display_id: 2,
                local_x: -1707,
                local_y: 0,
            },
        ];
        let phys_frac = compute_physical_positions(&frac, &desired_left).unwrap();
        assert_eq!(phys_frac[&1], (0, 0));
        assert_eq!(phys_frac[&2], (-2560, 0));

        frac.push(mk_disp(3, 5120, 0, 2560, 1440, 1.5, false));
        compute_logical_layout(&mut frac);
        assert_eq!(frac[2].info.local_x, 3414);
        assert!(compute_physical_positions(&frac, &desired_left).is_err());

        // 3. Unknown display ID is rejected cleanly.
        let bad = compute_physical_positions(
            &mixed,
            &[DisplayPosition {
                display_id: 999,
                local_x: 0,
                local_y: 0,
            }],
        );
        assert!(bad.is_err());
    }
}
