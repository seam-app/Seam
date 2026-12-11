//! Windows elevation check (`TokenElevation`) and opt-in UAC relaunch (`ShellExecuteW("runas")`).

use std::ffi::c_void;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowThreadProcessId, MessageBoxW, IDYES, MB_ICONQUESTION, MB_YESNO, SW_SHOWNORMAL,
};

use crate::{PermissionKind, PermissionStatus};

/// Returns `true` if the current Windows process token is elevated (running as Administrator).
pub(crate) fn is_elevated() -> bool {
    process_elevated(unsafe { GetCurrentProcess() })
}

pub(super) fn higher_privilege_window(hwnd: HWND) -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)); }
    let Ok(process) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let elevated = process_elevated(process);
    unsafe { let _ = CloseHandle(process); }
    elevated && !is_elevated()
}

fn process_elevated(process: HANDLE) -> bool {
    let mut token = HANDLE::default();
    // SAFETY: `GetCurrentProcess` returns a pseudo-handle; `token` is an out-param closed below.
    let opened = unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) };
    if opened.is_err() {
        return false;
    }

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned_len = 0u32;
    // SAFETY: `token` is valid for `TOKEN_QUERY` and `elevation` matches `TokenElevation`.
    let res = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast::<c_void>()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned_len,
        )
    };
    // SAFETY: Close the handle opened by `OpenProcessToken`.
    let _ = unsafe { CloseHandle(token) };

    res.is_ok() && elevation.TokenIsElevated != 0
}

/// Query Windows permission status and elevation guidance.
pub(crate) fn permissions() -> PermissionStatus {
    let elevated = is_elevated();
    let note = if elevated {
        Some(
            "Running elevated (Administrator). Elevated windows can receive input; UAC secure \
             desktop and Windows sign-in screen remain unsupported."
                .to_string(),
        )
    } else {
        Some(
            "Input cannot be injected into elevated (Administrator) windows unless Seam is run \
             as Administrator. UAC secure desktop and Windows sign-in screen are unsupported."
                .to_string(),
        )
    };

    PermissionStatus {
        accessibility: true,
        input_monitoring: true,
        elevated,
        note,
    }
}

/// Offer to relaunch the current executable elevated via `ShellExecuteW("runas")`.
///
/// Never elevates automatically on startup — prompts the user first with a confirmation dialog,
/// and invokes UAC `"runas"` only if the user explicitly confirms.
pub(crate) fn request_permissions() {
    if is_elevated() {
        return;
    }

    // SAFETY: Static UTF-16 string literals and standard `MessageBoxW` flags.
    let answer = unsafe {
        MessageBoxW(
            None,
            w!(
                "Seam is currently running without Administrator privileges.\n\n\
                 Controlling elevated (Administrator) windows requires running Seam as \
                 Administrator.\n\n\
                 Would you like to relaunch Seam as Administrator now?"
            ),
            w!("Seam — Run as Administrator"),
            MB_YESNO | MB_ICONQUESTION,
        )
    };

    if answer != IDYES {
        return;
    }

    if let Err(err) = relaunch_elevated() {
        tracing::warn!(error = %err, "Failed to relaunch Seam elevated via ShellExecuteW");
    }
}

pub(crate) fn request_permission(_kind: PermissionKind) {
    request_permissions();
}

/// Relaunch the current executable with the `"runas"` verb (UAC prompt).
///
/// Only strictly allowlisted startup flags (`--background`) are forwarded across the UAC
/// elevation boundary so untrusted command-line arguments cannot influence the elevated process.
fn relaunch_elevated() -> anyhow::Result<()> {
    let exe = std::env::current_exe()?;
    let exe_wide: Vec<u16> = exe.as_os_str().encode_wide().chain(Some(0)).collect();

    let args = filter_relaunch_args(std::env::args_os().skip(1));
    let args_wide: Vec<u16> = args.encode_utf16().chain(Some(0)).collect();
    let args_ptr = if args.is_empty() {
        PCWSTR::null()
    } else {
        PCWSTR(args_wide.as_ptr())
    };

    // SAFETY: `exe_wide` and `args_wide` are NUL-terminated UTF-16 buffers valid across the call.
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(exe_wide.as_ptr()),
            args_ptr,
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };

    // Per MSDN, `ShellExecuteW` returns an HINSTANCE > 32 on success.
    if (result.0 as isize) <= 32 {
        anyhow::bail!(
            "ShellExecuteW(\"runas\") failed with code {}",
            result.0 as isize
        );
    }
    Ok(())
}

fn filter_relaunch_args<I, S>(args: I) -> String
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let mut has_background = false;
    for arg in args {
        if arg.as_ref() == "--background" {
            has_background = true;
            break;
        }
    }
    if has_background {
        "--background".to_string()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permissions_reports_operable_on_windows() {
        let p = permissions();
        assert!(p.accessibility);
        assert!(p.input_monitoring);
        assert!(p.can_operate());
        assert!(p.note.is_some());
    }

    #[test]
    fn relaunch_args_only_allow_background_flag() {
        assert_eq!(filter_relaunch_args(["--config-dir", "C:\\evil"]), "");
        assert_eq!(
            filter_relaunch_args(["--evil=1", "--background", "\"quoted\""]),
            "--background"
        );
        assert_eq!(filter_relaunch_args(["--background", "--background"]), "--background");
    }
}
