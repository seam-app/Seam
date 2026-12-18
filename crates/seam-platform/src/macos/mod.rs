//! macOS platform backend (macOS 15+ / 26, Apple Silicon & Intel).
//!
//! Uses `objc2` 0.6 and Apple SDK-generated framework bindings (`objc2-core-graphics`,
//! `objc2-core-foundation`, `objc2-application-services`, `objc2-foundation`, `objc2-app-kit`),
//! with dynamic `dlsym` resolution for the two undocumented WindowServer / CoreDisplay helpers
//! (`CGSSetConnectionProperty` for background cursor hiding and
//! `CoreDisplay_DisplayCreateInfoDictionary` for off-main-thread display names).

#[cfg(target_os = "macos")]
mod capture;
#[cfg(target_os = "macos")]
mod cue;
#[cfg(target_os = "macos")]
mod displays;
#[cfg(target_os = "macos")]
mod ffi;
#[cfg(target_os = "macos")]
mod inject;
#[cfg_attr(target_os = "linux", allow(dead_code))]
pub(crate) mod logic;
#[cfg(target_os = "macos")]
mod permissions;
#[cfg(target_os = "macos")]
mod power;

#[cfg(target_os = "macos")]
use crate::{Capture, Displays, Inject, PermissionKind, PermissionStatus};

/// Perform one-time macOS process initialization (disable App Nap & timer coalescing for the
/// process lifetime via `NSProcessInfo`).
#[cfg(target_os = "macos")]
pub fn init_process() {
    ffi::init_process();
}

/// Unconditionally re-associate mouse/cursor and show cursor at startup.
#[cfg(target_os = "macos")]
pub fn heal_cursor() {
    ffi::heal_cursor();
}

#[cfg(target_os = "macos")]
pub fn backend() -> (Box<dyn Displays>, Box<dyn Capture>, Box<dyn Inject>) {
    (
        Box::new(displays::MacDisplays::new()),
        Box::new(capture::MacCapture::new()),
        Box::new(inject::MacInject::new()),
    )
}

#[cfg(target_os = "macos")]
pub fn permissions() -> PermissionStatus {
    permissions::permissions()
}

#[cfg(target_os = "macos")]
pub fn request_permissions() {
    permissions::request_permissions()
}

#[cfg(target_os = "macos")]
pub fn request_permission(kind: PermissionKind) {
    permissions::request_permission(kind)
}
