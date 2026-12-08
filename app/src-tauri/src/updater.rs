//! In-app update checking, signature-verified downloading, and safe installation.
//!
//! Runs strictly on Tauri's background async runtime—never on capture, input,
//! network, or audio hot paths. Update metadata and artifacts are treated as
//! untrusted until the Ed25519 minisign signature (including its signed version
//! comment) is verified.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{AppHandle, Manager};

use crate::bridge::Reply;

/// Public static release manifest URL (no secrets, no per-device parameters).
#[cfg(test)]
pub const UPDATE_ENDPOINT: &str =
    "https://github.com/zrscom/Seam/releases/latest/download/latest.json";

/// Allowed GitHub repository path prefix for release asset downloads.
#[cfg(any(test, feature = "real-engine"))]
const ALLOWED_GITHUB_PATH_PREFIX: &str = "/zrscom/Seam/releases/download/";

/// Exact GitHub release-asset CDN hosts allowed in download URLs.
#[cfg(any(test, feature = "real-engine"))]
const ALLOWED_GITHUB_ASSET_HOSTS: &[&str] = &[
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];

/// Prefix used for the unconfigured public key placeholder in `tauri.conf.json`.
#[cfg(any(test, feature = "real-engine"))]
pub const PLACEHOLDER_PUBKEY_PREFIX: &str = "REPLACE_WITH_";

/// One-shot marker written right before an update restart to preserve window visibility
/// and trigger the post-update `"updated"` notice on first launch of the new version.
const UPDATE_RESTART_MARKER_FILE: &str = "update-restart.json";

#[cfg(feature = "real-engine")]
const INITIAL_CHECK_DELAY_SECS: u64 = 20;
#[cfg(feature = "real-engine")]
const CHECK_INTERVAL_SECS: u64 = 6 * 60 * 60;
#[cfg(feature = "real-engine")]
const CHECK_JITTER_MAX_SECS: u64 = 30 * 60;
#[cfg(feature = "real-engine")]
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
#[cfg(feature = "real-engine")]
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
#[cfg(feature = "real-engine")]
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(250);

/// Lifecycle state of the in-app updater exposed in `snapshot.update.state`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateState {
    Idle,
    Checking,
    Available,
    Downloading,
    Ready,
    Error,
}

/// Active Space activities that restarting to install an update would interrupt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInterrupts {
    /// True when the shared cursor is currently on another computer in the Space.
    pub cursor: bool,
    /// True when this computer is actively sending or receiving Space audio.
    pub audio: bool,
    /// True when one or more clipboard file transfers are queued or active.
    pub transfer: bool,
}

/// CamelCase update state embedded in the UI `Snapshot` under `"update"`.
///
/// Snapshot field names (`current`, `available`, `notes`,
/// `state`, `progress`, `message`, `interrupts`), plus `configured` so the UI
/// knows when a build still carries the placeholder signing key.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSnapshot {
    pub current: String,
    pub configured: bool,
    pub available: Option<String>,
    pub notes: Option<String>,
    pub state: UpdateState,
    pub progress: Option<f64>,
    pub message: Option<String>,
    pub interrupts: UpdateInterrupts,
}

/// One-shot state saved right before restarting into an updated build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RestartMarker {
    pub from_version: String,
    pub hidden: bool,
}

/// Result of consuming any pending post-update restart marker on startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StartupUpdateEffect {
    /// True if the previous process was hidden in the tray when the update restarted it.
    pub start_hidden: bool,
    /// True if the running version differs from the version that initiated the update.
    pub show_updated_notice: bool,
}

/// Writes the one-shot restart marker to `config_dir/update-restart.json`.
#[cfg(any(test, feature = "real-engine"))]
pub fn write_restart_marker(config_dir: &Path, marker: &RestartMarker) {
    let path = config_dir.join(UPDATE_RESTART_MARKER_FILE);
    if let Ok(bytes) = serde_json::to_vec(marker) {
        let _ = std::fs::create_dir_all(config_dir);
        let _ = std::fs::write(path, bytes);
    }
}

/// Reads and deletes any one-shot restart marker from `config_dir/update-restart.json`.
pub fn consume_restart_marker(config_dir: &Path, current_version: &str) -> StartupUpdateEffect {
    let path = config_dir.join(UPDATE_RESTART_MARKER_FILE);
    let Ok(bytes) = std::fs::read(&path) else {
        return StartupUpdateEffect::default();
    };
    let _ = std::fs::remove_file(&path);
    let Ok(marker) = serde_json::from_slice::<RestartMarker>(&bytes) else {
        return StartupUpdateEffect::default();
    };
    StartupUpdateEffect {
        start_hidden: marker.hidden,
        show_updated_notice: marker.from_version.trim() != current_version.trim(),
    }
}

#[cfg(feature = "real-engine")]
fn config_dir_for_marker() -> PathBuf {
    let dir = seam_daemon::default_config_dir();
    #[cfg(debug_assertions)]
    let dir = std::env::var_os("SEAM_DEBUG_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or(dir);
    dir
}

#[cfg(all(feature = "mock-engine", not(feature = "real-engine")))]
fn config_dir_for_marker() -> PathBuf {
    PathBuf::new()
}

/// Returns `true` when `pubkey` looks like a real base64-encoded minisign public key
/// rather than an empty string or the `REPLACE_WITH_*` placeholder.
#[cfg(any(test, feature = "real-engine"))]
pub fn is_pubkey_configured(pubkey: &str) -> bool {
    let trimmed = pubkey.trim();
    if trimmed.is_empty() || trimmed.starts_with(PLACEHOLDER_PUBKEY_PREFIX) {
        return false;
    }
    // A base64-encoded minisign public key (untrusted comment + 42-byte key) is well over 40 chars
    // and consists strictly of standard base64 characters.
    trimmed.len() >= 40
        && trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
}

/// Returns `true` only when `candidate` is strictly newer than `current` under SemVer.
///
/// Downgrades and equal versions are always refused. When running a stable release
/// (`current.pre.is_empty()`), pre-release candidates are also refused so beta tags
/// cannot accidentally reach stable installations.
pub fn is_strictly_newer(current: &str, candidate: &str) -> Result<bool, String> {
    let cur = Version::parse(current.trim().trim_start_matches('v'))
        .map_err(|e| format!("Invalid current version '{current}': {e}"))?;
    let cand = Version::parse(candidate.trim().trim_start_matches('v'))
        .map_err(|e| format!("Invalid candidate version '{candidate}': {e}"))?;
    if cur.pre.is_empty() && !cand.pre.is_empty() {
        return Ok(false);
    }
    Ok(cand > cur)
}

/// Validates that an update artifact download URL uses HTTPS on an allowlisted
/// GitHub release host with no embedded credentials.
///
/// For `github.com`, the path is further restricted to `/zrscom/Seam/releases/download/`.
/// For CDN asset hosts, only GitHub's exact release-asset hosts are accepted (never wildcard
/// `*.githubusercontent.com` such as `raw.githubusercontent.com`).
#[cfg(any(test, feature = "real-engine"))]
pub fn validate_download_url(raw: &str) -> Result<(), String> {
    let url = tauri::Url::parse(raw).map_err(|_| "Invalid update download URL.".to_string())?;
    if url.scheme() != "https" {
        return Err("Update download URL must use HTTPS.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Update download URL must not contain credentials.".into());
    }
    let Some(host) = url.host_str() else {
        return Err("Update download URL is missing a host.".into());
    };
    if host.eq_ignore_ascii_case("github.com") {
        if !url.path().starts_with(ALLOWED_GITHUB_PATH_PREFIX) {
            return Err("Update download URL points outside the Seam releases repository.".into());
        }
        return Ok(());
    }
    let allowed_cdn = ALLOWED_GITHUB_ASSET_HOSTS
        .iter()
        .any(|allowed| host.eq_ignore_ascii_case(allowed));
    if !allowed_cdn {
        return Err("Update download URL points to an unexpected host.".into());
    }
    Ok(())
}

/// Computes fractional progress in `0.0..=1.0` when `total` is known and non-zero.
pub fn compute_progress(downloaded: u64, total: Option<u64>) -> Option<f64> {
    let total = total.filter(|&t| t > 0)?;
    let frac = (downloaded as f64 / total as f64).clamp(0.0, 1.0);
    Some(frac)
}

/// Derives which active Space activities would be interrupted by restarting to install.
pub fn compute_interrupts(base_snapshot: &Value) -> UpdateInterrupts {
    if base_snapshot["space"].is_null() {
        return UpdateInterrupts::default();
    }
    let local_id = base_snapshot["local"]["id"].as_str();
    let active_host = base_snapshot["activeHost"].as_str();
    let cursor = matches!((local_id, active_host), (Some(local), Some(active)) if active != local);

    let audio_output_host = base_snapshot["audio"]["outputHost"].as_str();
    let audio_state = base_snapshot["audio"]["state"].as_str();
    let audio = local_id.is_some()
        && ((audio_output_host == local_id && audio_state != Some("off"))
            || audio_state == Some("streaming"));

    let transfer = base_snapshot["transfers"]
        .as_array()
        .is_some_and(|rows| {
            rows.iter()
                .any(|row| matches!(row["state"].as_str(), Some("queued" | "active")))
        });

    UpdateInterrupts {
        cursor,
        audio,
        transfer,
    }
}

/// Pure, unit-testable state machine for update check and installation lifecycle.
#[derive(Debug, Clone)]
pub struct UpdateMachine {
    current: String,
    configured: bool,
    state: UpdateState,
    available: Option<String>,
    notes: Option<String>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    progress_override: Option<f64>,
    message: Option<String>,
    updated_notice: bool,
}

impl UpdateMachine {
    pub fn new(current: impl Into<String>, configured: bool) -> Self {
        Self {
            current: current.into(),
            configured,
            state: UpdateState::Idle,
            available: None,
            notes: None,
            downloaded_bytes: 0,
            total_bytes: None,
            progress_override: None,
            message: None,
            updated_notice: false,
        }
    }

    pub fn set_updated_notice(&mut self, pending: bool) {
        self.updated_notice = pending;
    }

    pub fn has_updated_notice(&self) -> bool {
        self.updated_notice
    }

    #[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
    pub fn from_mock_value(value: Option<&Value>, fallback_version: &str) -> Self {
        let Some(v) = value.filter(|v| v.is_object()) else {
            return Self::new(fallback_version, true);
        };
        let state = serde_json::from_value(v["state"].clone()).unwrap_or(UpdateState::Idle);
        let progress = v["progress"].as_f64().map(|p| p.clamp(0.0, 1.0));
        Self {
            current: v["current"]
                .as_str()
                .unwrap_or(fallback_version)
                .to_string(),
            configured: v["configured"].as_bool().unwrap_or(true),
            state,
            available: v["available"].as_str().map(ToString::to_string),
            notes: v["notes"].as_str().map(ToString::to_string),
            downloaded_bytes: 0,
            total_bytes: None,
            progress_override: progress,
            message: v["message"].as_str().map(ToString::to_string),
            updated_notice: false,
        }
    }

    /// Applies an optional `SEAM_MOCK_UPDATE_STATE` preset for quick UI preview in mock mode.
    #[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
    pub fn apply_mock_preset(&mut self, preset: &str) {
        match preset.trim().to_ascii_lowercase().as_str() {
            "idle" => {
                self.configured = true;
                self.state = UpdateState::Idle;
                self.available = None;
                self.notes = None;
                self.progress_override = None;
                self.message = None;
            }
            "checking" => {
                self.configured = true;
                self.state = UpdateState::Checking;
                self.available = None;
                self.notes = None;
                self.progress_override = None;
                self.message = None;
            }
            "available" => {
                self.configured = true;
                self.state = UpdateState::Available;
                self.available = Some(next_mock_patch_version(&self.current));
                self.notes = Some(
                    "Audio no longer breaks up in long sessions.\nThe cursor enters at the edge it crossed."
                        .into(),
                );
                self.progress_override = None;
                self.message = None;
            }
            "downloading" => {
                self.configured = true;
                self.state = UpdateState::Downloading;
                self.available = Some(next_mock_patch_version(&self.current));
                self.notes = Some("Audio no longer breaks up in long sessions.".into());
                self.progress_override = Some(0.42);
                self.message = None;
            }
            "downloading-unknown" => {
                self.configured = true;
                self.state = UpdateState::Downloading;
                self.available = Some(next_mock_patch_version(&self.current));
                self.notes = None;
                self.downloaded_bytes = 0;
                self.total_bytes = None;
                self.progress_override = None;
                self.message = None;
            }
            "ready" => {
                self.configured = true;
                self.state = UpdateState::Ready;
                self.available = Some(next_mock_patch_version(&self.current));
                self.notes = None;
                self.progress_override = Some(1.0);
                self.message = None;
            }
            "error" => {
                self.configured = true;
                self.state = UpdateState::Error;
                self.available = Some(next_mock_patch_version(&self.current));
                self.notes = None;
                self.progress_override = None;
                self.message = Some("Download failed: connection closed".into());
            }
            "check-error" => {
                self.configured = true;
                self.state = UpdateState::Error;
                self.available = None;
                self.notes = None;
                self.progress_override = None;
                self.message = Some("Could not reach the update server.".into());
            }
            "updated" => {
                self.configured = true;
                self.state = UpdateState::Idle;
                self.available = None;
                self.notes = None;
                self.progress_override = None;
                self.message = None;
                self.updated_notice = true;
            }
            "unconfigured" => {
                self.configured = false;
                self.state = UpdateState::Idle;
                self.available = None;
                self.notes = None;
                self.progress_override = None;
                self.message = None;
            }
            _ => {}
        }
    }

    #[cfg(feature = "real-engine")]
    pub fn is_configured(&self) -> bool {
        self.configured
    }

    pub fn state(&self) -> UpdateState {
        self.state
    }

    #[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
    pub fn current(&self) -> &str {
        &self.current
    }

    #[cfg(test)]
    pub fn available(&self) -> Option<&str> {
        self.available.as_deref()
    }

    pub fn snapshot(&self, base_snapshot: &Value) -> UpdateSnapshot {
        let progress = match self.state {
            UpdateState::Downloading => self
                .progress_override
                .or_else(|| compute_progress(self.downloaded_bytes, self.total_bytes)),
            UpdateState::Ready => Some(1.0),
            _ => None,
        };
        UpdateSnapshot {
            current: self.current.clone(),
            configured: self.configured,
            available: self.available.clone(),
            notes: self.notes.clone(),
            state: self.state,
            progress,
            message: if self.state == UpdateState::Error {
                self.message.clone()
            } else {
                None
            },
            interrupts: compute_interrupts(base_snapshot),
        }
    }

    /// Starts an update check. Returns `Ok(true)` if the caller should perform the network check,
    /// `Ok(false)` if a check or install is already running (caller should treat as no-op),
    /// or `Err` if updates are not configured and this was a manual check.
    pub fn begin_check(&mut self, manual: bool) -> Result<bool, String> {
        if !self.configured {
            return if manual {
                Err("Automatic updates are not configured in this build.".into())
            } else {
                Ok(false)
            };
        }
        if matches!(
            self.state,
            UpdateState::Checking | UpdateState::Downloading | UpdateState::Ready
        ) {
            return Ok(false);
        }
        // Background checks stay quiet when an update is already advertised.
        if manual || self.state != UpdateState::Available {
            self.state = UpdateState::Checking;
            self.message = None;
        }
        Ok(true)
    }

    pub fn finish_check_available(
        &mut self,
        version: String,
        notes: Option<String>,
    ) -> Result<(), String> {
        if !is_strictly_newer(&self.current, &version)? {
            self.finish_check_up_to_date();
            return Ok(());
        }
        self.state = UpdateState::Available;
        self.available = Some(version);
        self.notes = notes.filter(|s| !s.trim().is_empty());
        self.downloaded_bytes = 0;
        self.total_bytes = None;
        self.progress_override = None;
        self.message = None;
        Ok(())
    }

    pub fn finish_check_up_to_date(&mut self) {
        self.state = UpdateState::Idle;
        self.available = None;
        self.notes = None;
        self.downloaded_bytes = 0;
        self.total_bytes = None;
        self.progress_override = None;
        self.message = None;
    }

    #[cfg(any(test, feature = "real-engine"))]
    pub fn finish_check_error(&mut self, manual: bool, message: String) {
        if manual {
            self.state = UpdateState::Error;
            self.message = Some(message);
        } else {
            // Silent background failure: restore Available if an update was already known, else Idle.
            self.state = if self.available.is_some() {
                UpdateState::Available
            } else {
                UpdateState::Idle
            };
            self.message = None;
        }
    }

    pub fn begin_download(&mut self) -> Result<(), String> {
        if !self.configured {
            return Err("Automatic updates are not configured in this build.".into());
        }
        if self.state == UpdateState::Downloading {
            return Err("An update is already being downloaded.".into());
        }
        let Some(avail) = self.available.as_deref() else {
            return Err("No update is available to install.".into());
        };
        if !is_strictly_newer(&self.current, avail)? {
            return Err("Refusing to install a version that is not newer than the current one.".into());
        }
        self.state = UpdateState::Downloading;
        self.downloaded_bytes = 0;
        self.total_bytes = None;
        self.progress_override = None;
        self.message = None;
        Ok(())
    }

    pub fn record_download_progress(&mut self, downloaded: u64, total: Option<u64>) {
        if self.state == UpdateState::Downloading {
            self.downloaded_bytes = downloaded;
            self.progress_override = None;
            if let Some(t) = total {
                self.total_bytes = Some(t);
            }
        }
    }

    pub fn mark_ready(&mut self) {
        if self.state == UpdateState::Downloading {
            if let Some(total) = self.total_bytes {
                self.downloaded_bytes = self.downloaded_bytes.max(total);
            }
            self.progress_override = Some(1.0);
            self.state = UpdateState::Ready;
        }
    }

    #[cfg(any(test, feature = "real-engine"))]
    pub fn fail_install(&mut self, message: String) {
        // Keep `available` and `notes` so the UI can offer Retry.
        self.state = UpdateState::Error;
        self.downloaded_bytes = 0;
        self.total_bytes = None;
        self.progress_override = None;
        self.message = Some(message);
    }

    #[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
    pub fn finish_mock_install(&mut self) {
        if let Some(next) = self.available.take() {
            self.current = next;
        }
        self.state = UpdateState::Idle;
        self.notes = None;
        self.downloaded_bytes = 0;
        self.total_bytes = None;
        self.progress_override = None;
        self.message = None;
        self.updated_notice = true;
    }
}

struct ControllerInner {
    machine: UpdateMachine,
    #[cfg(feature = "real-engine")]
    pending: Option<tauri_plugin_updater::Update>,
    #[cfg(feature = "real-engine")]
    installing: bool,
}

/// Tauri-managed updater controller coordinating checks, downloads, and safe installs.
pub struct UpdateController {
    inner: Mutex<ControllerInner>,
}

impl UpdateController {
    #[cfg(feature = "real-engine")]
    pub fn new(app: &AppHandle, show_updated_notice: bool) -> Self {
        let current = app.package_info().version.to_string();
        let configured = configured_pubkey_from_config(app).is_some_and(|k| is_pubkey_configured(&k));
        let mut machine = UpdateMachine::new(current, configured);
        machine.set_updated_notice(show_updated_notice);
        Self {
            inner: Mutex::new(ControllerInner {
                machine,
                pending: None,
                installing: false,
            }),
        }
    }

    #[cfg(all(feature = "mock-engine", not(feature = "real-engine")))]
    pub fn new_mock(app: &AppHandle, initial_snapshot: &Value) -> Self {
        let fallback = app.package_info().version.to_string();
        let mut machine = UpdateMachine::from_mock_value(initial_snapshot.get("update"), &fallback);
        if let Ok(preset) = std::env::var("SEAM_MOCK_UPDATE_STATE") {
            machine.apply_mock_preset(&preset);
        }
        Self {
            inner: Mutex::new(ControllerInner { machine }),
        }
    }

    pub fn snapshot(&self, base_snapshot: &Value) -> UpdateSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .machine
            .snapshot(base_snapshot)
    }

    pub fn has_updated_notice(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .machine
            .has_updated_notice()
    }

    pub fn dismiss_updated_notice(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .machine
            .set_updated_notice(false);
    }

    /// Starts the background check loop (initial startup check after a short settle delay,
    /// then every 6 hours + jitter). No-op when the updater is unconfigured or in mock mode.
    pub fn start_background_checks(&self, app: AppHandle) {
        #[cfg(feature = "real-engine")]
        {
            let configured = self
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .machine
                .is_configured();
            if !configured {
                return;
            }
            tauri::async_runtime::spawn(async move {
                let startup_jitter = random_jitter_secs(15);
                tokio::time::sleep(Duration::from_secs(INITIAL_CHECK_DELAY_SECS + startup_jitter))
                    .await;
                loop {
                    let _ = run_check(&app, false).await;
                    let jitter = random_jitter_secs(CHECK_JITTER_MAX_SECS);
                    tokio::time::sleep(Duration::from_secs(CHECK_INTERVAL_SECS + jitter)).await;
                }
            });
        }
        #[cfg(not(feature = "real-engine"))]
        {
            let _ = app;
        }
    }
}

/// Reads and consumes any startup restart marker for the running app version.
pub fn consume_startup_effect(app: &AppHandle) -> StartupUpdateEffect {
    let dir = config_dir_for_marker();
    if dir.as_os_str().is_empty() {
        return StartupUpdateEffect::default();
    }
    let current = app.package_info().version.to_string();
    consume_restart_marker(&dir, &current)
}

#[cfg(feature = "real-engine")]
fn save_restart_marker_for_app(app: &AppHandle) {
    let dir = config_dir_for_marker();
    if dir.as_os_str().is_empty() {
        return;
    }
    let hidden = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .map(|visible| !visible)
        .unwrap_or(false);
    let marker = RestartMarker {
        from_version: app.package_info().version.to_string(),
        hidden,
    };
    write_restart_marker(&dir, &marker);
}

/// Reads the updater `pubkey` string from Tauri's parsed plugin config, if present.
#[cfg(feature = "real-engine")]
fn configured_pubkey_from_config(app: &AppHandle) -> Option<String> {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|v| v.get("pubkey"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
}

#[cfg(feature = "real-engine")]
fn random_jitter_secs(max_inclusive: u64) -> u64 {
    if max_inclusive == 0 {
        return 0;
    }
    let bytes = uuid::Uuid::new_v4();
    let sample = u64::from_le_bytes(bytes.as_bytes()[..8].try_into().unwrap());
    sample % (max_inclusive + 1)
}

/// Configures the official `tauri-plugin-updater` plugin with Seam's strict upgrade-only
/// comparator. Only compiled when `real-engine` is enabled.
#[cfg(feature = "real-engine")]
pub fn build_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry, tauri_plugin_updater::Config> {
    tauri_plugin_updater::Builder::new()
        .default_version_comparator(|current, release| {
            if current.pre.is_empty() && !release.version.pre.is_empty() {
                return false;
            }
            release.version > current
        })
        .build()
}

/// Formats `tauri_plugin_updater::Error` into a safe, concise user-facing message.
#[cfg(feature = "real-engine")]
fn describe_updater_error(err: &tauri_plugin_updater::Error) -> String {
    use tauri_plugin_updater::Error;
    match err {
        Error::Minisign(_)
        | Error::SignatureUtf8(_)
        | Error::Base64(_)
        | Error::MissingSignedVersion
        | Error::SignedVersionMismatch { .. } => {
            "Update signature verification failed.".into()
        }
        Error::Network(_) | Error::Reqwest(_) | Error::ReleaseNotFound => {
            "Could not reach the update server.".into()
        }
        Error::TargetNotFound(_)
        | Error::TargetsNotFound(_)
        | Error::UnsupportedOs
        | Error::UnsupportedArch => "No update package is available for this computer.".into(),
        Error::InsecureTransportProtocol => "Update endpoint must use HTTPS.".into(),
        Error::Io(io_err) if io_err.kind() == std::io::ErrorKind::PermissionDenied => {
            "Could not install the update because of a file permission error.".into()
        }
        _ => "Update failed. Please try again later.".into(),
    }
}

#[cfg(feature = "real-engine")]
fn build_updater(app: &AppHandle, timeout: Duration) -> Reply<tauri_plugin_updater::Updater> {
    use tauri_plugin_updater::UpdaterExt;

    let builder = app
        .updater_builder()
        .timeout(timeout)
        // Enforce HTTPS on every request and every HTTP redirect hop.
        .configure_client(|client| client.https_only(true));
    #[cfg(windows)]
    let builder = {
        let app_for_exit = app.clone();
        builder.on_before_exit(move || {
            // Persist visibility + prior version before exiting into NSIS.
            save_restart_marker_for_app(&app_for_exit);
            // Always stop the engine cleanly (return cursor, release held keys, unmute speakers,
            // cancel transfers, flush config) before handing off to the NSIS installer and exiting.
            crate::shutdown_engine(&app_for_exit);
            app_for_exit.cleanup_before_exit();
        })
    };
    builder.build().map_err(|e| describe_updater_error(&e))
}

#[cfg(feature = "real-engine")]
pub async fn run_check(app: &AppHandle, manual: bool) -> Reply<UpdateSnapshot> {
    let should_run = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.installing {
            false
        } else {
            inner.machine.begin_check(manual)?
        }
    };
    if !should_run {
        return current_update_snapshot(app);
    }
    crate::bridge::emit_snapshot(app);

    let updater = match build_updater(app, CHECK_TIMEOUT) {
        Ok(u) => u,
        Err(msg) => {
            let ctrl = app.state::<UpdateController>();
            ctrl.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .machine
                .finish_check_error(manual, msg.clone());
            crate::bridge::emit_snapshot(app);
            return if manual {
                Err(msg)
            } else {
                current_update_snapshot(app)
            };
        }
    };

    let check_result = updater.check().await;

    match check_result {
        Ok(Some(update)) => {
            if let Err(msg) = validate_download_url(update.download_url.as_str()) {
                let ctrl = app.state::<UpdateController>();
                ctrl.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .machine
                    .finish_check_error(manual, msg.clone());
                crate::bridge::emit_snapshot(app);
                return if manual {
                    Err(msg)
                } else {
                    current_update_snapshot(app)
                };
            }
            let version = update.version.clone();
            let notes = update.body.clone();
            let outcome = {
                let ctrl = app.state::<UpdateController>();
                let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
                match inner.machine.finish_check_available(version, notes) {
                    Ok(()) => {
                        if inner.machine.state() == UpdateState::Available {
                            inner.pending = Some(update);
                        } else {
                            inner.pending = None;
                        }
                        Ok(())
                    }
                    Err(msg) => {
                        inner.pending = None;
                        inner.machine.finish_check_error(manual, msg.clone());
                        Err(msg)
                    }
                }
            };
            crate::bridge::emit_snapshot(app);
            if let Err(msg) = outcome {
                return if manual {
                    Err(msg)
                } else {
                    current_update_snapshot(app)
                };
            }
            current_update_snapshot(app)
        }
        Ok(None) => {
            {
                let ctrl = app.state::<UpdateController>();
                let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.machine.finish_check_up_to_date();
                inner.pending = None;
            }
            crate::bridge::emit_snapshot(app);
            current_update_snapshot(app)
        }
        Err(err) => {
            let msg = describe_updater_error(&err);
            {
                let ctrl = app.state::<UpdateController>();
                ctrl.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .machine
                    .finish_check_error(manual, msg.clone());
            }
            crate::bridge::emit_snapshot(app);
            if manual {
                Err(msg)
            } else {
                current_update_snapshot(app)
            }
        }
    }
}

#[cfg(feature = "real-engine")]
pub async fn run_install(app: &AppHandle) -> Reply<()> {
    let mut update = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.installing {
            return Err("An update is already being installed.".into());
        }
        inner.machine.begin_download()?;
        let Some(pending) = inner.pending.clone() else {
            let msg = "No verified update metadata is loaded. Check for updates again.".to_string();
            inner.machine.fail_install(msg.clone());
            drop(inner);
            crate::bridge::emit_snapshot(app);
            return Err(msg);
        };
        inner.installing = true;
        pending
    };

    // Re-verify upgrade monotonicity and HTTPS host before touching the network.
    if let Err(msg) = validate_download_url(update.download_url.as_str()).and_then(|()| {
        let cur = app.package_info().version.to_string();
        if is_strictly_newer(&cur, &update.version)? {
            Ok(())
        } else {
            Err("Refusing to install a version that is not newer than the current one.".into())
        }
    }) {
        finish_install_error(app, msg.clone());
        return Err(msg);
    }

    update.timeout = Some(DOWNLOAD_TIMEOUT);
    crate::bridge::emit_snapshot(app);

    let app_for_progress = app.clone();
    let mut downloaded: u64 = 0;
    let mut last_emit = std::time::Instant::now()
        .checked_sub(PROGRESS_EMIT_INTERVAL)
        .unwrap_or_else(std::time::Instant::now);
    let mut last_pct: Option<u8> = None;

    let bytes = match update
        .download(
            |chunk_len, total| {
                downloaded = downloaded.saturating_add(chunk_len as u64);
                let pct = compute_progress(downloaded, total).map(|f| (f * 100.0).round() as u8);
                let ctrl = app_for_progress.state::<UpdateController>();
                ctrl.inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .machine
                    .record_download_progress(downloaded, total);
                if pct != last_pct && last_emit.elapsed() >= PROGRESS_EMIT_INTERVAL {
                    last_pct = pct;
                    last_emit = std::time::Instant::now();
                    crate::bridge::emit_snapshot(&app_for_progress);
                }
            },
            || {},
        )
        .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            let msg = describe_updater_error(&err);
            finish_install_error(app, msg.clone());
            return Err(msg);
        }
    };

    // Signature and signed-version check passed inside `download()`.
    {
        let ctrl = app.state::<UpdateController>();
        ctrl.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .machine
            .mark_ready();
    }
    crate::bridge::emit_snapshot(app);

    // Run installation off the async worker pool.
    // - Windows: `update.install()` extracts the verified NSIS setup.exe, runs our `on_before_exit`
    //   hook (which writes the restart marker, shuts down the engine cleanly, and releases
    //   tray/single-instance locks), spawns the passive NSIS updater (`/P /UPDATE /R`), and exits.
    // - macOS: `update.install()` atomically swaps `/Applications/Seam.app` and returns `Ok(())`;
    //   only after it succeeds do we save the restart marker, shut down the engine, and call
    //   `app.restart()`.
    let install_join = tauri::async_runtime::spawn_blocking(move || update.install(&bytes)).await;
    let install_result = match install_join {
        Ok(res) => res,
        Err(e) => {
            let msg = format!("Update installer task failed: {e}");
            finish_install_error(app, msg.clone());
            return Err(msg);
        }
    };

    if let Err(err) = install_result {
        let msg = describe_updater_error(&err);
        finish_install_error(app, msg.clone());
        return Err(msg);
    }

    #[cfg(not(windows))]
    {
        save_restart_marker_for_app(app);
        let app_for_shutdown = app.clone();
        let _ = tauri::async_runtime::spawn_blocking(move || {
            crate::shutdown_engine(&app_for_shutdown);
        })
        .await;
        app.restart();
    }

    #[cfg(windows)]
    Ok(())
}

#[cfg(feature = "real-engine")]
fn finish_install_error(app: &AppHandle, msg: String) {
    let ctrl = app.state::<UpdateController>();
    let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
    inner.installing = false;
    inner.machine.fail_install(msg);
    drop(inner);
    crate::bridge::emit_snapshot(app);
}

#[cfg(all(feature = "mock-engine", not(feature = "real-engine")))]
pub async fn run_check(app: &AppHandle, manual: bool) -> Reply<UpdateSnapshot> {
    let should_run = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.machine.begin_check(manual)?
    };
    if !should_run {
        return current_update_snapshot(app);
    }
    crate::bridge::emit_snapshot(app);

    tokio::time::sleep(Duration::from_millis(450)).await;

    {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next_version = next_mock_patch_version(inner.machine.current());
        let _ = inner.machine.finish_check_available(
            next_version,
            Some(
                "Audio no longer breaks up in long sessions.\nThe cursor enters at the edge it crossed."
                    .into(),
            ),
        );
    }
    crate::bridge::emit_snapshot(app);
    current_update_snapshot(app)
}

#[cfg(all(feature = "mock-engine", not(feature = "real-engine")))]
pub async fn run_install(app: &AppHandle) -> Reply<()> {
    let already_ready = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.machine.state() == UpdateState::Ready {
            true
        } else {
            inner.machine.begin_download()?;
            false
        }
    };

    if !already_ready {
        crate::bridge::emit_snapshot(app);

        let total: u64 = 16 * 1024 * 1024;
        for step in 1..=4u64 {
            tokio::time::sleep(Duration::from_millis(250)).await;
            {
                let ctrl = app.state::<UpdateController>();
                let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner
                    .machine
                    .record_download_progress(total * step / 4, Some(total));
            }
            crate::bridge::emit_snapshot(app);
        }

        {
            let ctrl = app.state::<UpdateController>();
            ctrl.inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .machine
                .mark_ready();
        }
        crate::bridge::emit_snapshot(app);
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    {
        let ctrl = app.state::<UpdateController>();
        ctrl.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .machine
            .finish_mock_install();
    }
    crate::bridge::emit_snapshot(app);
    Ok(())
}

#[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
fn next_mock_patch_version(current: &str) -> String {
    match Version::parse(current.trim_start_matches('v')) {
        Ok(mut v) => {
            v.patch += 1;
            v.pre = semver::Prerelease::EMPTY;
            v.build = semver::BuildMetadata::EMPTY;
            v.to_string()
        }
        Err(_) => "0.8.1".into(),
    }
}

fn current_update_snapshot(app: &AppHandle) -> Reply<UpdateSnapshot> {
    let base = app.state::<crate::bridge::Bridge>().snapshot()?;
    Ok(app.state::<UpdateController>().snapshot(&base))
}

#[tauri::command]
pub async fn check_update(app: AppHandle) -> Reply<Value> {
    let snap = run_check(&app, true).await?;
    serde_json::to_value(snap).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn install_update(app: AppHandle) -> Reply<()> {
    run_install(&app).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn pubkey_configuration_detects_placeholders_and_real_keys() {
        assert!(!is_pubkey_configured(""));
        assert!(!is_pubkey_configured("   "));
        assert!(!is_pubkey_configured("REPLACE_WITH_TAURI_UPDATER_PUBLIC_KEY"));
        assert!(!is_pubkey_configured("not-a-valid-key!"));
        // Public minisign-verify test vector (base64-encoded public key, not a Seam secret).
        let sample_pubkey =
            "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkgRTc2MjBGMThCMjRCOEUxRgpSV1FmNkxSQ0dBOWk1M21sWWVjTzRJelQ1MVRHUHB2V3VjTlNDaDFDQk0wUVRhTG43M1k3R0ZPMw==";
        assert!(is_pubkey_configured(sample_pubkey));
    }

    #[test]
    fn version_comparison_refuses_downgrades_equal_and_prereleases_on_stable() {
        assert!(is_strictly_newer("0.8.0", "0.8.1").unwrap());
        assert!(is_strictly_newer("0.8.0", "v0.9.0").unwrap());
        assert!(is_strictly_newer("0.8.9", "0.10.0").unwrap());
        assert!(is_strictly_newer("0.8.0", "1.0.0").unwrap());

        // Equal and older versions are strictly refused.
        assert!(!is_strictly_newer("0.8.0", "0.8.0").unwrap());
        assert!(!is_strictly_newer("0.8.1", "0.8.0").unwrap());
        assert!(!is_strictly_newer("1.0.0", "0.9.9").unwrap());

        // Stable installs refuse pre-releases; pre-release installs may upgrade to newer pre-releases or stable.
        assert!(!is_strictly_newer("0.8.0", "0.8.1-beta.1").unwrap());
        assert!(is_strictly_newer("0.8.1-beta.1", "0.8.1-beta.2").unwrap());
        assert!(is_strictly_newer("0.8.1-beta.1", "0.8.1").unwrap());

        // Malformed versions fail explicitly.
        assert!(is_strictly_newer("0.8.0", "not-a-version").is_err());
        assert!(is_strictly_newer("bad", "0.8.1").is_err());
    }

    #[test]
    fn download_url_validation_requires_https_and_exact_github_release_hosts() {
        assert!(validate_download_url(
            "https://github.com/zrscom/Seam/releases/download/v0.8.1/Seam_0.8.1_x64-setup.exe"
        )
        .is_ok());
        assert!(validate_download_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123"
        )
        .is_ok());
        assert!(validate_download_url(
            "https://release-assets.githubusercontent.com/github-production-release-asset/123"
        )
        .is_ok());
        assert!(validate_download_url(
            "https://github-releases.githubusercontent.com/123/Seam.exe"
        )
        .is_ok());

        // Must reject other repos on github.com and arbitrary *.githubusercontent.com hosts.
        assert!(validate_download_url(
            "https://github.com/attacker/evil/releases/download/v0.8.1/Seam.exe"
        )
        .is_err());
        assert!(validate_download_url(
            "https://raw.githubusercontent.com/attacker/evil/main/Seam.exe"
        )
        .is_err());
        assert!(validate_download_url(
            "http://github.com/zrscom/Seam/releases/download/v0.8.1/Seam.exe"
        )
        .is_err());
        assert!(validate_download_url("https://evil.example/Seam.exe").is_err());
        assert!(validate_download_url(
            "https://user:pass@github.com/zrscom/Seam/releases/download/v0.8.1/Seam.exe"
        )
        .is_err());
        assert!(validate_download_url("file:///C:/Seam.exe").is_err());
    }

    #[test]
    fn progress_computation_clamps_to_unit_interval_and_handles_unknown_length() {
        assert_eq!(compute_progress(0, None), None);
        assert_eq!(compute_progress(100, Some(0)), None);
        assert_eq!(compute_progress(0, Some(1000)), Some(0.0));
        assert_eq!(compute_progress(500, Some(1000)), Some(0.5));
        assert_eq!(compute_progress(1500, Some(1000)), Some(1.0));
    }

    #[test]
    fn mock_value_parses_bundled_fixture_and_falls_back_cleanly() {
        let mock: Value = serde_json::from_str(include_str!("mock-space.json"))
            .expect("valid mock-space.json");
        let m = UpdateMachine::from_mock_value(mock.get("update"), "0.7.0");
        assert_eq!(m.current(), "0.8.0");
        assert_eq!(m.available(), Some("0.8.1"));
        assert_eq!(m.state(), UpdateState::Available);

        let fallback = UpdateMachine::from_mock_value(None, "0.7.0");
        assert_eq!(fallback.current(), "0.7.0");
        assert_eq!(fallback.state(), UpdateState::Idle);
    }

    #[test]
    fn restart_marker_is_one_shot_and_detects_version_change() {
        let dir = std::env::temp_dir().join(format!("seam-updater-marker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();

        assert_eq!(
            consume_restart_marker(&dir, "0.8.1"),
            StartupUpdateEffect::default()
        );

        write_restart_marker(
            &dir,
            &RestartMarker {
                from_version: "0.8.0".into(),
                hidden: true,
            },
        );
        let effect = consume_restart_marker(&dir, "0.8.1");
        assert_eq!(
            effect,
            StartupUpdateEffect {
                start_hidden: true,
                show_updated_notice: true,
            }
        );
        // Consumed once; second read returns default.
        assert_eq!(
            consume_restart_marker(&dir, "0.8.1"),
            StartupUpdateEffect::default()
        );

        // Same version does not show "Updated" notice, but preserves hidden state.
        write_restart_marker(
            &dir,
            &RestartMarker {
                from_version: "0.8.1".into(),
                hidden: true,
            },
        );
        assert_eq!(
            consume_restart_marker(&dir, "0.8.1"),
            StartupUpdateEffect {
                start_hidden: true,
                show_updated_notice: false,
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn interruption_flags_reflect_cursor_audio_and_transfers() {
        let local = "00000000-0000-4000-8000-000000000001";
        let peer = "00000000-0000-4000-8000-000000000002";

        // Not in a Space -> never interrupts anything.
        let no_space = json!({
            "local": { "id": local },
            "space": null,
            "activeHost": peer,
            "audio": { "outputHost": local, "state": "receiving" },
            "transfers": [{ "state": "active" }]
        });
        assert_eq!(compute_interrupts(&no_space), UpdateInterrupts::default());

        // In Space, cursor local, audio off, only finished transfers -> no interruption.
        let calm = json!({
            "local": { "id": local },
            "space": { "code": "ABCD-1234-EF" },
            "activeHost": local,
            "audio": { "outputHost": null, "state": "off" },
            "transfers": [
                { "state": "done" },
                { "state": "cancelled" },
                { "state": "offered" }
            ]
        });
        assert_eq!(compute_interrupts(&calm), UpdateInterrupts::default());

        // Cursor on remote peer.
        let remote_cursor = json!({
            "local": { "id": local },
            "space": { "code": "ABCD-1234-EF" },
            "activeHost": peer,
            "audio": { "outputHost": null, "state": "off" },
            "transfers": []
        });
        assert_eq!(
            compute_interrupts(&remote_cursor),
            UpdateInterrupts {
                cursor: true,
                audio: false,
                transfer: false,
            }
        );

        // Local host is audio output (waiting or receiving) or actively streaming.
        let audio_sink = json!({
            "local": { "id": local },
            "space": { "code": "ABCD-1234-EF" },
            "activeHost": local,
            "audio": { "outputHost": local, "state": "waiting" },
            "transfers": []
        });
        assert_eq!(
            compute_interrupts(&audio_sink),
            UpdateInterrupts {
                cursor: false,
                audio: true,
                transfer: false,
            }
        );

        let audio_sender = json!({
            "local": { "id": local },
            "space": { "code": "ABCD-1234-EF" },
            "activeHost": local,
            "audio": { "outputHost": peer, "state": "streaming" },
            "transfers": []
        });
        assert_eq!(
            compute_interrupts(&audio_sender),
            UpdateInterrupts {
                cursor: false,
                audio: true,
                transfer: false,
            }
        );

        // Queued transfer active.
        let transfer = json!({
            "local": { "id": local },
            "space": { "code": "ABCD-1234-EF" },
            "activeHost": local,
            "audio": { "outputHost": null, "state": "off" },
            "transfers": [{ "state": "queued" }]
        });
        assert_eq!(
            compute_interrupts(&transfer),
            UpdateInterrupts {
                cursor: false,
                audio: false,
                transfer: true,
            }
        );
    }

    #[test]
    fn state_machine_handles_background_silent_failures_and_install_lifecycle() {
        let base = json!({ "space": null });
        let mut m = UpdateMachine::new("0.8.0", true);
        assert_eq!(m.state(), UpdateState::Idle);

        // Background check starts and fails silently without surfacing an error.
        assert_eq!(m.begin_check(false), Ok(true));
        assert_eq!(m.state(), UpdateState::Checking);
        m.finish_check_error(false, "offline".into());
        assert_eq!(m.state(), UpdateState::Idle);
        assert_eq!(m.snapshot(&base).message, None);

        // Manual check fails loudly.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_error(true, "Could not reach the update server.".into());
        assert_eq!(m.state(), UpdateState::Error);
        assert_eq!(
            m.snapshot(&base).message.as_deref(),
            Some("Could not reach the update server.")
        );

        // Downgrade announcement is treated as up to date.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.7.0".into(), None).unwrap();
        assert_eq!(m.state(), UpdateState::Idle);
        assert_eq!(m.available(), None);

        // Strictly newer release transitions to Available.
        assert_eq!(m.begin_check(false), Ok(true));
        m.finish_check_available("0.8.1".into(), Some("Fixes".into()))
            .unwrap();
        assert_eq!(m.state(), UpdateState::Available);
        assert_eq!(m.available(), Some("0.8.1"));

        // Subsequent background check failure preserves Available state silently.
        assert_eq!(m.begin_check(false), Ok(true));
        assert_eq!(m.state(), UpdateState::Available);
        m.finish_check_error(false, "timeout".into());
        assert_eq!(m.state(), UpdateState::Available);
        assert_eq!(m.snapshot(&base).message, None);

        // Download -> failure preserves available for retry.
        m.begin_download().unwrap();
        assert_eq!(m.state(), UpdateState::Downloading);
        m.record_download_progress(500, Some(1000));
        assert_eq!(m.snapshot(&base).progress, Some(0.5));
        // Concurrent check is ignored while downloading.
        assert_eq!(m.begin_check(true), Ok(false));
        m.fail_install("Signature mismatch".into());
        assert_eq!(m.state(), UpdateState::Error);
        assert_eq!(m.available(), Some("0.8.1"));

        // Retry download -> Ready -> mock completion sets updated_notice.
        m.begin_download().unwrap();
        m.record_download_progress(1000, Some(1000));
        m.mark_ready();
        assert_eq!(m.state(), UpdateState::Ready);
        assert_eq!(m.snapshot(&base).progress, Some(1.0));
        m.finish_mock_install();
        assert_eq!(m.state(), UpdateState::Idle);
        assert_eq!(m.current(), "0.8.1");
        assert_eq!(m.available(), None);
        assert!(m.has_updated_notice());
    }

    #[test]
    fn unconfigured_updater_disables_cleanly() {
        let mut m = UpdateMachine::new("0.8.0", false);
        assert_eq!(m.begin_check(false), Ok(false));
        assert_eq!(m.state(), UpdateState::Idle);
        assert!(m.begin_check(true).is_err());
        assert!(m.begin_download().is_err());
    }

    #[test]
    fn tauri_config_and_mock_space_updater_contracts_are_valid() {
        let conf: Value = serde_json::from_str(include_str!("../tauri.conf.json"))
            .expect("valid tauri.conf.json");
        let updater = &conf["plugins"]["updater"];
        assert_eq!(
            updater["endpoints"],
            json!([UPDATE_ENDPOINT]),
            "updater endpoint must point to the public repository latest.json"
        );
        assert_eq!(updater["requireSignedVersion"], json!(true));
        assert_eq!(updater["windows"]["installMode"], json!("passive"));
        assert_eq!(conf["bundle"]["windows"]["nsis"]["installMode"], json!("currentUser"));

        let mock: Value = serde_json::from_str(include_str!("mock-space.json"))
            .expect("valid mock-space.json");
        let update_snap: UpdateSnapshot = serde_json::from_value(mock["update"].clone())
            .expect("mock-space.json update block matches UpdateSnapshot contract");
        assert!(update_snap.configured);
        assert_eq!(update_snap.state, UpdateState::Available);
        assert!(is_strictly_newer(
            &update_snap.current,
            update_snap.available.as_deref().unwrap()
        )
        .unwrap());
        assert_eq!(update_snap.interrupts, compute_interrupts(&mock));
    }

    #[test]
    fn mock_presets_cover_all_update_ui_states() {
        let base = json!({ "space": null });
        let mut m = UpdateMachine::new("0.8.0", true);
        for (preset, expected) in [
            ("idle", UpdateState::Idle),
            ("checking", UpdateState::Checking),
            ("available", UpdateState::Available),
            ("downloading", UpdateState::Downloading),
            ("downloading-unknown", UpdateState::Downloading),
            ("ready", UpdateState::Ready),
            ("error", UpdateState::Error),
            ("check-error", UpdateState::Error),
            ("updated", UpdateState::Idle),
            ("unconfigured", UpdateState::Idle),
        ] {
            m.apply_mock_preset(preset);
            let snap = m.snapshot(&base);
            assert_eq!(snap.state, expected, "preset '{preset}'");
            if preset == "downloading" {
                assert_eq!(snap.progress, Some(0.42));
            }
            if preset == "downloading-unknown" {
                assert_eq!(snap.progress, None);
            }
            if preset == "updated" {
                assert!(m.has_updated_notice());
            }
            if preset == "unconfigured" {
                assert!(!snap.configured);
            }
        }
    }
}
