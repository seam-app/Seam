#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod bridge;
mod diagnostics;
mod update_attempt;
mod updater;

use std::sync::Mutex;

use serde_json::Value;
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};

/// Manages the tray menu, tooltip, and dot-indicator icon so they stay in sync with snapshots.
pub(crate) struct TrayController {
    menu: Menu<tauri::Wry>,
    active: MenuItem<tauri::Wry>,
    stay: CheckMenuItem<tauri::Wry>,
    icon_normal: Image<'static>,
    icon_dot: Image<'static>,
    state: Mutex<TraySyncState>,
}

#[derive(Default)]
struct TraySyncState {
    update_item: Option<MenuItem<tauri::Wry>>,
    last_active: String,
    last_label: Option<(String, bool)>,
    last_tooltip: String,
    last_dot: bool,
    /// The "Stay here" item as last drawn: text, ticked, enabled.
    last_stay: Option<(String, bool, bool)>,
}

fn tray_update_state(update: &Value) -> &str {
    let state = update["state"].as_str().unwrap_or("idle");
    // A remembered refusal belongs in Settings only. Suppress the menu item, dot and tooltip.
    if state == "error" && update["blockedKnown"] == true
        && update["blocked"].is_string() && update["failed"].is_null()
    {
        return "idle";
    }
    state
}

impl TrayController {
    fn new(
        menu: Menu<tauri::Wry>,
        active: MenuItem<tauri::Wry>,
        stay: CheckMenuItem<tauri::Wry>,
        icon_normal: Image<'static>,
    ) -> Self {
        let icon_dot = make_tray_dot_icon(&icon_normal);
        Self {
            menu,
            active,
            stay,
            icon_normal,
            icon_dot,
            state: Mutex::new(TraySyncState {
                last_tooltip: "Seam".into(),
                ..TraySyncState::default()
            }),
        }
    }

    pub(crate) fn sync(&self, app: &AppHandle, snapshot: &Value) {
        let active_id = &snapshot["activeHost"];
        let local = &snapshot["local"];
        let peer = snapshot["peers"]
            .as_array()
            .and_then(|peers| peers.iter().find(|p| p["id"] == *active_id));
        let host_name = peer
            .unwrap_or(local)["name"]
            .as_str()
            .unwrap_or("Seam");
        let active_text = format!("Active computer · {host_name}");

        let upd = &snapshot["update"];
        let upd_state = tray_update_state(upd);
        let avail = upd["available"].as_str();

        let desired_item: Option<(String, bool)> = match upd_state {
            "available" => avail.map(|v| (format!("Update to {v}…"), true)),
            "downloading" => Some(("Downloading update".into(), false)),
            "ready" => Some(("Restart to update…".into(), true)),
            "error" => avail.map(|v| (format!("Update to {v}…"), true)),
            _ => None,
        };

        // "Stay here": the cursor is kept on the computer it is on.
        let staying = !snapshot["stay"].is_null();
        let others = snapshot["peers"]
            .as_array()
            .is_some_and(|peers| peers.iter().any(|p| p["id"] != local["id"] && p["online"] == true));
        let desired_stay = (format!("Stay on {host_name}"), staying, staying || others);
        let staying_tooltip = format!("Seam · Staying on {host_name}");

        // An update that did not take waits here while the window is closed (see `starts_hidden`).
        let update_failed = !upd["failed"].is_null();
        let desired_tooltip = match upd_state {
            _ if update_failed => "Seam · Update not installed",
            "ready" => "Seam · Restart to update",
            "available" | "downloading" => "Seam · Update available",
            "error" if avail.is_some() => "Seam · Update available",
            _ if staying => staying_tooltip.as_str(),
            _ => "Seam",
        };

        let desired_dot = update_failed
            || matches!(upd_state, "available" | "ready")
            || (upd_state == "error" && avail.is_some());

        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.last_active != active_text {
            let _ = self.active.set_text(&active_text);
            st.last_active = active_text;
        }
        // Always set the tick: a click on the item changes it before Seam has answered.
        let _ = self.stay.set_checked(desired_stay.1);
        if st.last_stay.as_ref() != Some(&desired_stay) {
            let _ = self.stay.set_text(&desired_stay.0);
            let _ = self.stay.set_enabled(desired_stay.2);
            st.last_stay = Some(desired_stay);
        }

        if st.last_label != desired_item {
            match (&desired_item, &st.update_item) {
                (Some((text, enabled)), Some(item)) => {
                    let _ = item.set_text(text);
                    let _ = item.set_enabled(*enabled);
                }
                (Some((text, enabled)), None) => {
                    if let Ok(item) = MenuItem::with_id(app, "update", text, *enabled, None::<&str>) {
                        // Insert right after "Open Seam" (0), "Active computer" (1) and
                        // "Stay here" (2).
                        if self.menu.insert(&item, 3).is_ok() {
                            st.update_item = Some(item);
                        }
                    }
                }
                (None, Some(item)) => {
                    let _ = self.menu.remove(item);
                    st.update_item = None;
                }
                (None, None) => {}
            }
            st.last_label = desired_item;
        }

        if let Some(tray) = app.tray_by_id("seam") {
            if st.last_tooltip != desired_tooltip {
                let _ = tray.set_tooltip(Some(desired_tooltip));
                st.last_tooltip = desired_tooltip.into();
            }
            if st.last_dot != desired_dot {
                let icon = if desired_dot {
                    self.icon_dot.clone()
                } else {
                    self.icon_normal.clone()
                };
                let _ = tray.set_icon(Some(icon));
                let _ = tray.set_icon_as_template(true);
                st.last_dot = desired_dot;
            }
        }
    }
}

/// Produces a monochrome tray icon variant with a filled 4px-on-16px-grid dot in the top-right
/// corner (stays monochrome for macOS template rendering).
fn make_tray_dot_icon(base: &Image<'static>) -> Image<'static> {
    let w = base.width();
    let h = base.height();
    let mut rgba = base.rgba().to_vec();
    if w == 0 || h == 0 || rgba.len() != (w as usize) * (h as usize) * 4 {
        return base.clone();
    }
    // 4px diameter on a 16px grid -> radius = w * 0.125, centered near top-right corner.
    let radius = (w as f32 * 0.14).max(2.0);
    let cx = w as f32 - radius - (w as f32 * 0.04);
    let cy = radius + (h as f32 * 0.04);
    let r_outer = radius + 0.6;
    let r_inner = (radius - 0.6).max(0.0);

    for y in 0..h {
        for x in 0..w {
            let dx = (x as f32 + 0.5) - cx;
            let dy = (y as f32 + 0.5) - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= r_outer {
                let coverage = if dist <= r_inner {
                    1.0
                } else {
                    ((r_outer - dist) / (r_outer - r_inner)).clamp(0.0, 1.0)
                };
                let idx = ((y * w + x) * 4) as usize;
                let a = (coverage * 255.0).round() as u8;
                if a >= rgba[idx + 3] {
                    rgba[idx] = 255;
                    rgba[idx + 1] = 255;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = a;
                }
            }
        }
    }
    Image::new_owned(rgba, w, h)
}

/// Show a blocking native error dialog for a failure that stops the app from starting.
#[cfg(target_os = "windows")]
fn show_fatal_error(message: &str) {
    #[link(name = "user32")]
    extern "system" {
        fn MessageBoxW(
            hwnd: *mut std::ffi::c_void,
            text: *const u16,
            caption: *const u16,
            kind: u32,
        ) -> i32;
    }
    const MB_ICONERROR: u32 = 0x10;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (text, caption) = (wide(message), wide("Seam"));
    // SAFETY: both pointers are NUL-terminated UTF-16 buffers that outlive the call.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), caption.as_ptr(), MB_ICONERROR) };
}

#[cfg(target_os = "macos")]
fn show_fatal_error(message: &str) {
    // The text is passed as an argument, so nothing in it is read as AppleScript.
    let _ = std::process::Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display alert \"Seam\" message (item 1 of argv) as critical",
            "-e",
            "end run",
            message,
        ])
        .status();
}

/// Linux has no dialog of its own: ask whichever desktop helper is installed, and say it on the
/// terminal too. The text is passed as an argument, so nothing in it is read as a command.
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn show_fatal_error(message: &str) {
    eprintln!("{message}");
    let helpers: [(&str, &[&str]); 2] = [
        ("zenity", &["--error", "--no-markup", "--title", "Seam", "--text"]),
        ("kdialog", &["--title", "Seam", "--error"]),
    ];
    for (program, args) in helpers {
        if std::process::Command::new(program).args(args).arg(message).status().is_ok() {
            return;
        }
    }
}

fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        #[cfg(target_os = "macos")]
        let _ = app.set_activation_policy(tauri::ActivationPolicy::Regular);
        #[cfg(target_os = "windows")]
        let _ = window.set_skip_taskbar(false);
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
        if let Some(bridge) = app.try_state::<bridge::Bridge>() {
            bridge.set_app_window_focused(true);
        }
        let _ = window.emit("seam-window-shown", ());
        // Showing a tray window need not cause a focus transition.
        #[cfg(all(windows, feature = "real-engine"))]
        updater::note_visible_refusal(app);
    }
}

fn hide_window(app: &AppHandle) {
    if let Some(bridge) = app.try_state::<bridge::Bridge>() {
        bridge.set_app_window_focused(false);
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.emit("seam-window-hidden", ());
        let _ = window.hide();
        #[cfg(target_os = "windows")]
        let _ = window.set_skip_taskbar(true);
        #[cfg(target_os = "macos")]
        let _ = app.set_activation_policy(tauri::ActivationPolicy::Accessory);
    }
}

pub(crate) fn shutdown_engine(app: &AppHandle) {
    if let Some(bridge) = app.try_state::<bridge::Bridge>() {
        bridge.shutdown();
    }
}

fn main() {
    // Before anything else: a helper process of this same program does its one job and exits
    // here, without a window, a tray icon or the single-instance check.
    #[cfg(feature = "real-engine")]
    seam_daemon::run_helper_process_if_asked();
    // Only with `SEAM_TRACE_FOCUS=1`: the focus trace goes to a file in the configuration
    // folder. Without the variable this does nothing.
    #[cfg(feature = "real-engine")]
    seam_daemon::start_focus_trace_file_if_asked();
    let login = tauri_plugin_autostart::Builder::new()
        .app_name("Seam")
        .arg("--background");
    #[cfg(target_os = "macos")]
    let login = login.macos_launcher(tauri_plugin_autostart::MacosLauncher::LaunchAgent);
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            show_window(app)
        }))
        .plugin(login.build());
    #[cfg(feature = "real-engine")]
    let builder = builder.plugin(updater::build_plugin());
    builder
        .setup(|app| {
            let startup_effect = updater::consume_startup_effect(app.handle());
            let show = MenuItem::with_id(app, "show", "Open Seam", true, None::<&str>)?;
            let active = MenuItem::with_id(app, "active", "Active computer", false, None::<&str>)?;
            let stay =
                CheckMenuItem::with_id(app, "stay", "Stay on this computer", false, false, None::<&str>)?;
            let separator = PredefinedMenuItem::separator(app)?;
            let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &active, &stay, &separator, &quit])?;
            let base_icon = app
                .default_window_icon()
                .expect("bundled Seam icon")
                .clone()
                .to_owned();
            TrayIconBuilder::with_id("seam")
                .icon(base_icon.clone())
                .icon_as_template(true)
                .tooltip("Seam")
                .menu(&menu)
                .show_menu_on_left_click(cfg!(target_os = "macos"))
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => show_window(app),
                    "stay" => bridge::toggle_stay(app.clone()),
                    "update" => {
                        show_window(app);
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.emit("seam-update-open", ());
                        }
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if !cfg!(target_os = "macos") {
                            show_window(tray.app_handle());
                        }
                    }
                })
                .build(app)?;
            app.manage(TrayController::new(menu, active, stay, base_icon));
            if let Err(message) = bridge::attach(app.handle(), &startup_effect) {
                // A release build has no console, so without this the app would just vanish.
                show_fatal_error(&message);
                std::process::exit(1);
            }
            let start_hidden = update_attempt::starts_hidden(
                startup_effect.start_hidden,
                std::env::args_os().any(|arg| arg == update_attempt::BACKGROUND_ARG),
                startup_effect.failure.is_some(),
            );
            if start_hidden {
                hide_window(app.handle());
            } else {
                show_window(app.handle());
            }
            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                hide_window(window.app_handle());
            }
            WindowEvent::Focused(focused) => {
                #[cfg(all(windows, feature = "real-engine"))]
                if *focused && window.label() == "main" {
                    updater::note_visible_refusal(window.app_handle());
                }
                if let Some(bridge) = window.app_handle().try_state::<bridge::Bridge>() {
                    bridge.set_app_window_focused(*focused);
                }
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            diagnostics::save_diagnostics,
            diagnostics::show_diagnostics_folder,
            bridge::get_snapshot,
            bridge::create_space,
            bridge::join_space,
            bridge::cancel_join,
            bridge::leave_space,
            bridge::apply_layout,
            bridge::move_display,
            bridge::snap_host_displays,
            bridge::validate_layout,
            bridge::set_host_lock_arrangement,
            bridge::revert_layout,
            bridge::set_options,
            bridge::set_hotkey,
            bridge::reset_hotkey,
            bridge::record_hotkeys,
            bridge::clipboard_history,
            bridge::restore_clipboard_item,
            bridge::remove_clipboard_item,
            bridge::clear_clipboard_history,
            bridge::set_stay,
            bridge::get_shortcuts,
            bridge::cancel_transfer,
            bridge::request_permissions,
            bridge::request_permission,
            bridge::relaunch_app,
            bridge::set_allow_joins,
            bridge::remove_member,
            bridge::change_password,
            bridge::new_join_code,
            bridge::dismiss_code_advice,
            bridge::get_space_password,
            bridge::connect_manual,
            bridge::dismiss_notice,
            bridge::set_audio_output_host,
            bridge::set_audio_send,
            bridge::request_audio_permission,
            bridge::restart_audio,
            updater::check_update,
            updater::install_update,
            updater::set_update_channel,
            updater::dismiss_update_failure,
            updater::open_update_download_page
        ])
        .build(tauri::generate_context!())
        .expect("could not build Seam")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if let RunEvent::Reopen { .. } = event {
                show_window(app);
            }
            if let RunEvent::Exit = event {
                shutdown_engine(app);
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_update_is_quiet_in_the_tray_only_when_known() {
        let mut update = serde_json::json!({
            "state": "error", "available": "1.0.1", "blocked": "policy", "blockedKnown": true
        });
        assert_eq!(tray_update_state(&update), "idle");
        update["failed"] = serde_json::json!({"reason":"notApplied"});
        assert_eq!(tray_update_state(&update), "error");
        update["failed"] = Value::Null;
        update["blockedKnown"] = Value::Bool(false);
        assert_eq!(tray_update_state(&update), "error");
        update["state"] = Value::from("available");
        assert_eq!(tray_update_state(&update), "available");
    }

    #[test]
    fn tray_dot_icon_adds_opaque_top_right_dot_without_changing_dimensions() {
        let base = Image::new_owned(vec![0u8; 32 * 32 * 4], 32, 32);
        let dotted = make_tray_dot_icon(&base);
        assert_eq!(dotted.width(), 32);
        assert_eq!(dotted.height(), 32);
        // Top-right area should now have opaque white pixels; bottom-left stays transparent.
        let top_right_idx = ((5 * 32 + 26) * 4) as usize;
        assert_eq!(dotted.rgba()[top_right_idx + 3], 255);
        let bottom_left_idx = ((26 * 32 + 5) * 4) as usize;
        assert_eq!(dotted.rgba()[bottom_left_idx + 3], 0);
    }
}
