//! macOS TCC permission checks and prompts for Accessibility and Input Monitoring.
//!
//! # Code Signing & TCC Persistence
//!
//! macOS Transparency, Consent, and Control (TCC) binds Accessibility and Input Monitoring
//! approvals to the application's **code-signing designated requirement**:
//!
//! - **Unsigned binaries** (or rebuilt binaries whose ad-hoc CDHash changes) will lose TCC trust
//!   on rebuild and must be removed/re-added in System Settings.
//! - **App bundle distribution**: the `.app` bundle (bundle ID `app.seam.desktop`) must be
//!   code-signed for TCC grants to persist across launches. Ad-hoc signing
//!   (`codesign --force --deep --sign - --identifier app.seam.desktop Seam.app`) works for a
//!   fixed binary; for persistence across rebuilds during development, sign with a stable local
//!   self-signed certificate or an Apple Developer ID certificate.
//! - **Running from a terminal** (e.g. `cargo run --example mac_probe`): macOS attributes TCC
//!   checks to the parent terminal app (Terminal.app, iTerm2, Ghostty, VS Code, etc.), so grant
//!   Accessibility and Input Monitoring to that terminal app and restart it.

use std::process::Command;
use std::sync::Once;

use objc2_application_services::{
    kAXTrustedCheckOptionPrompt, AXIsProcessTrusted, AXIsProcessTrustedWithOptions,
};
use objc2_core_foundation::{CFBoolean, CFDictionary};
use objc2_core_graphics::{CGPreflightListenEventAccess, CGRequestListenEventAccess};

use crate::{PermissionKind, PermissionStatus};

const ACCESSIBILITY_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";
const INPUT_MONITORING_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";

static AX_PROMPTED: Once = Once::new();
static IM_PROMPTED: Once = Once::new();

fn open_system_settings_pane(url: &str) {
    match Command::new("/usr/bin/open").arg(url).status() {
        Ok(status) if status.success() => {
            tracing::info!(url, "Opened macOS System Settings pane");
        }
        Ok(status) => {
            tracing::warn!(
                url,
                code = ?status.code(),
                "Failed to open macOS System Settings pane"
            );
        }
        Err(err) => {
            tracing::warn!(
                url,
                error = %err,
                "Failed to launch /usr/bin/open for macOS System Settings"
            );
        }
    }
}

/// Check whether Accessibility (`AXIsProcessTrusted`) and Input Monitoring
/// (`CGPreflightListenEventAccess`) permissions are currently granted.
pub fn permissions() -> PermissionStatus {
    // SAFETY: `AXIsProcessTrusted` takes no pointers and is thread-safe to query.
    let accessibility = unsafe { AXIsProcessTrusted() };
    let input_monitoring = CGPreflightListenEventAccess();

    let note = match (accessibility, input_monitoring) {
        (true, true) => None,
        (false, false) => Some(
            "Grant Accessibility and Input Monitoring permissions in System Settings -> Privacy & Security, then restart Seam."
                .to_string(),
        ),
        (false, true) => Some(
            "Grant Accessibility permission in System Settings -> Privacy & Security -> Accessibility, then restart Seam."
                .to_string(),
        ),
        (true, false) => Some(
            "Grant Input Monitoring permission in System Settings -> Privacy & Security -> Input Monitoring, then restart Seam."
                .to_string(),
        ),
    };

    PermissionStatus {
        accessibility,
        input_monitoring,
        elevated: false,
        note,
    }
}

/// Prompt for a single macOS TCC permission (at most once per process) and open its dedicated
/// System Settings pane.
pub fn request_permission(kind: PermissionKind) {
    match kind {
        PermissionKind::Accessibility => {
            AX_PROMPTED.call_once(|| {
                // SAFETY: `kAXTrustedCheckOptionPrompt` is a static immutable `CFString` exported
                // by ApplicationServices.framework.
                let prompt_key = unsafe { kAXTrustedCheckOptionPrompt };
                let prompt_val = CFBoolean::new(true);
                let options = CFDictionary::from_slices(&[prompt_key], &[prompt_val]);
                // SAFETY: `options` is a valid CFDictionary<CFString, CFBoolean> matching the
                // documented `kAXTrustedCheckOptionPrompt` schema.
                let trusted = unsafe { AXIsProcessTrustedWithOptions(Some(options.as_opaque())) };
                tracing::info!(
                    accessibility = trusted,
                    "Prompted macOS Accessibility permission"
                );
            });
            open_system_settings_pane(ACCESSIBILITY_SETTINGS_URL);
        }
        PermissionKind::InputMonitoring => {
            IM_PROMPTED.call_once(|| {
                let listen = CGRequestListenEventAccess();
                tracing::info!(
                    input_monitoring = listen,
                    "Prompted macOS Input Monitoring permission"
                );
            });
            open_system_settings_pane(INPUT_MONITORING_SETTINGS_URL);
        }
    }
}

/// Trigger the first missing macOS TCC permission prompt and open its System Settings pane
/// without firing both prompts simultaneously.
pub fn request_permissions() {
    let status = permissions();
    if !status.accessibility {
        request_permission(PermissionKind::Accessibility);
    } else if !status.input_monitoring {
        request_permission(PermissionKind::InputMonitoring);
    }
}
