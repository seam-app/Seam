//! Rich pointer/scroll input descriptors shared by the platform backends and the wire
//! protocol (v0.2 contract).
//!
//! The goal is that a receiver can reproduce *what kind of device* produced the input:
//! a mouse wheel must look like a mouse wheel on macOS (so third-party tools such as
//! Mos / LinearMouse / Scroll Reverser treat it as a mouse), and a trackpad gesture must
//! look like a trackpad (continuous pixel scrolling with gesture and momentum phases).

use serde::{Deserialize, Serialize};

/// Physical device class that produced a pointer or scroll event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PointerDevice {
    /// Unknown — receivers should fall back to the `precise` heuristic.
    #[default]
    Unknown,
    /// Mouse with a notched or free-spinning wheel.
    Mouse,
    /// Touchpad / trackpad (Windows Precision Touchpad, Apple trackpad, Magic Mouse surface).
    Trackpad,
}

/// Finger gesture phase of a trackpad scroll (macOS `kCGScrollWheelEventScrollPhase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScrollPhase {
    /// Not a gesture (mouse wheel) or the phase is unknown.
    #[default]
    None,
    MayBegin,
    Began,
    Changed,
    Ended,
    Cancelled,
}

/// Inertial (momentum) phase after the fingers lifted (macOS `kCGScrollWheelEventMomentumPhase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MomentumPhase {
    #[default]
    None,
    Began,
    Changed,
    Ended,
}

/// One scroll event.
///
/// Sign convention (same as the v0.1 `Wheel`): `+dy` = content scrolls up / wheel away from
/// the user, `+dx` = scroll right. Natural-scrolling inversion has already been applied by the
/// source OS, so receivers must not invert again.
///
/// Units: when `device == Mouse` and the wheel is notched, `dx/dy` are in Windows wheel units
/// (120.0 = one detent). When `device == Trackpad` (or `precise == true`), they are in
/// logical pixels/points.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScrollEvent {
    pub dx: f32,
    pub dy: f32,
    pub precise: bool,
    pub device: PointerDevice,
    pub phase: ScrollPhase,
    pub momentum: MomentumPhase,
}
