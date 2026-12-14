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

/// Manifest of the newest released version. GitHub's "latest" never points at a pre-release, so
/// this URL only ever announces stable versions. It is also the endpoint in `tauri.conf.json`.
/// Public and static: no secrets, no per-device parameters.
///
/// The `-v2` files are the manifests for 0.8.5 and newer. Every release also carries `latest.json`
/// and `beta.json` under the old names: 0.8.4 and older read those, and their download links use
/// the address the repository had before it moved. This build never reads them.
#[cfg(any(test, feature = "real-engine"))]
pub const STABLE_ENDPOINT: &str =
    "https://github.com/seam-app/Seam/releases/latest/download/latest-v2.json";

/// Manifest of the newest version of any kind, pre-releases included. It lives in the fixed
/// `update-channel` release, where the release workflow replaces it on every beta and every
/// stable release, and only ever with a higher version.
#[cfg(any(test, feature = "real-engine"))]
pub const BETA_ENDPOINT: &str =
    "https://github.com/seam-app/Seam/releases/download/update-channel/beta-v2.json";

/// Which releases this computer is offered. Saved per computer as `options.updateChannel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    /// Released versions only.
    #[default]
    Stable,
    /// Released versions and pre-releases (`X.Y.Z-beta.N`), for people who agreed to test.
    Beta,
}

impl UpdateChannel {
    /// Reads the saved setting. Only the exact word `"beta"` opts in: a missing, misspelt or
    /// unknown value is `Stable`.
    pub fn from_setting(value: Option<&str>) -> Self {
        match value {
            Some("beta") => Self::Beta,
            _ => Self::Stable,
        }
    }

    /// The channel saved in a UI snapshot (`options.updateChannel`).
    pub fn from_snapshot(snapshot: &Value) -> Self {
        Self::from_setting(snapshot["options"]["updateChannel"].as_str())
    }

    /// The word saved in the settings.
    pub fn as_setting(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    /// The manifests to read for this channel. Each is read on its own and the highest version
    /// wins (see [`newest_candidate`]), so Beta is never behind Stable, and a missing or stale
    /// beta manifest costs nothing but the beta.
    #[cfg(any(test, feature = "real-engine"))]
    pub fn endpoints(self) -> &'static [&'static str] {
        match self {
            Self::Stable => &[STABLE_ENDPOINT],
            Self::Beta => &[BETA_ENDPOINT, STABLE_ENDPOINT],
        }
    }
}

/// True when `version` is a pre-release such as `0.8.4-beta.1`.
pub fn is_prerelease(version: &str) -> bool {
    Version::parse(version.trim().trim_start_matches('v')).is_ok_and(|v| !v.pre.is_empty())
}

/// Picks the highest version among the answers of several manifests and returns its index.
/// Versions that do not parse are skipped.
#[cfg(any(test, feature = "real-engine"))]
pub fn newest_candidate<'a>(versions: impl IntoIterator<Item = &'a str>) -> Option<usize> {
    versions
        .into_iter()
        .enumerate()
        .filter_map(|(i, v)| Some((i, Version::parse(v.trim().trim_start_matches('v')).ok()?)))
        .reduce(|best, next| if next.1 > best.1 { next } else { best })
        .map(|(i, _)| i)
}

/// Allowed GitHub repository path prefix for release asset downloads. One repository only: the
/// manifests this build reads (`latest-v2.json`, `beta-v2.json`) never link anywhere else.
#[cfg(any(test, feature = "real-engine"))]
const ALLOWED_GITHUB_PATH_PREFIX: &str = "/seam-app/Seam/releases/download/";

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
/// knows when a build still carries the placeholder signing key, `channel` (this computer's
/// update channel) and `prerelease` (the running build is a beta).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateSnapshot {
    pub current: String,
    #[serde(default)]
    pub channel: UpdateChannel,
    #[serde(default)]
    pub prerelease: bool,
    pub configured: bool,
    pub available: Option<String>,
    pub notes: Option<String>,
    pub state: UpdateState,
    pub progress: Option<f64>,
    pub message: Option<String>,
    pub interrupts: UpdateInterrupts,
    /// This copy of Seam does not install updates itself: it says that one exists and where
    /// to get it. See `installs_its_own_updates`.
    #[serde(default)]
    pub manual: bool,
}

/// What `begin_download` answers on a copy that does not install updates itself.
pub const MANUAL_INSTALL_MESSAGE: &str = "This copy of Seam was installed from a .deb or .rpm package and does not update itself. Download the new package and install it over this one.";

/// Whether this copy of Seam downloads and installs an update itself.
///
/// On Linux only the AppImage does: its update is one file of the person's own, replaced in
/// place. A copy installed from a .deb or .rpm package would have to become root to update
/// itself. The updater plugin does that by handing a package file in a folder of the same user
/// to `pkexec`, where any other program of that user can replace the file while the password
/// is being typed, and it asks for the password in a window of its own when `pkexec` is
/// refused. Such a copy says that a new version exists and leaves installing it to the person
/// and the system's package tools.
pub fn installs_its_own_updates(linux: bool, appimage: bool) -> bool {
    !linux || appimage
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

/// The one rule for what may be installed: `candidate` must be strictly newer than `current`
/// under SemVer, and on the Stable channel it must not be a pre-release.
///
/// Downgrades and equal versions are refused on both channels. A beta sorts below its final
/// version (`0.8.4-beta.2 < 0.8.4`), so a computer on a beta is offered the final version on
/// either channel, and a computer that went back to Stable keeps its beta until then.
pub fn channel_accepts(channel: UpdateChannel, current: &Version, candidate: &Version) -> bool {
    if channel == UpdateChannel::Stable && !candidate.pre.is_empty() {
        return false;
    }
    candidate > current
}

/// [`channel_accepts`] for version strings; a malformed version is an error, never an update.
pub fn is_update_for_channel(
    channel: UpdateChannel,
    current: &str,
    candidate: &str,
) -> Result<bool, String> {
    let cur = Version::parse(current.trim().trim_start_matches('v'))
        .map_err(|e| format!("Invalid current version '{current}': {e}"))?;
    let cand = Version::parse(candidate.trim().trim_start_matches('v'))
        .map_err(|e| format!("Invalid candidate version '{candidate}': {e}"))?;
    Ok(channel_accepts(channel, &cur, &cand))
}

/// Validates that an update artifact download URL uses HTTPS on an allowlisted
/// GitHub release host with no embedded credentials.
///
/// For `github.com`, the path is further restricted to `/seam-app/Seam/releases/download/`.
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
    channel: UpdateChannel,
    configured: bool,
    state: UpdateState,
    available: Option<String>,
    notes: Option<String>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    progress_override: Option<f64>,
    message: Option<String>,
    updated_notice: bool,
    manual: bool,
}

impl UpdateMachine {
    pub fn new(current: impl Into<String>, configured: bool) -> Self {
        Self {
            current: current.into(),
            channel: UpdateChannel::Stable,
            configured,
            state: UpdateState::Idle,
            available: None,
            notes: None,
            downloaded_bytes: 0,
            total_bytes: None,
            progress_override: None,
            message: None,
            updated_notice: false,
            manual: false,
        }
    }

    /// For a copy that does not install updates itself (see `installs_its_own_updates`).
    pub fn with_manual_install(mut self, manual: bool) -> Self {
        self.manual = manual;
        self
    }

    pub fn channel(&self) -> UpdateChannel {
        self.channel
    }

    /// Sets the channel read from the saved settings at start, before any check has run.
    pub fn with_channel(mut self, channel: UpdateChannel) -> Self {
        self.channel = channel;
        self
    }

    /// Whether the channel may change now. It may not while an update is being downloaded or
    /// waits for its restart: that update was chosen under the old channel.
    pub fn can_switch_channel(&self) -> Result<(), String> {
        if matches!(self.state, UpdateState::Downloading | UpdateState::Ready) {
            return Err("An update is being installed. Change the channel after it finishes.".into());
        }
        Ok(())
    }

    /// Switches the channel. Whatever was offered or being checked belonged to the old channel
    /// and is dropped, so a beta found on Beta is never left on offer after going back to Stable.
    /// Returns `false` when nothing changed.
    pub fn switch_channel(&mut self, channel: UpdateChannel) -> Result<bool, String> {
        if channel == self.channel {
            return Ok(false);
        }
        self.can_switch_channel()?;
        self.channel = channel;
        self.finish_check_up_to_date();
        Ok(true)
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
            channel: UpdateChannel::from_setting(v["channel"].as_str()),
            configured: v["configured"].as_bool().unwrap_or(true),
            state,
            available: v["available"].as_str().map(ToString::to_string),
            notes: v["notes"].as_str().map(ToString::to_string),
            downloaded_bytes: 0,
            total_bytes: None,
            progress_override: progress,
            message: v["message"].as_str().map(ToString::to_string),
            updated_notice: false,
            manual: v["manual"].as_bool().unwrap_or(false),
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
                self.notes = Some(MOCK_NOTES.into());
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
            // The running build itself is a beta, to preview the "Beta" tag in Settings.
            "beta-build" => {
                self.configured = true;
                self.current = next_mock_version(&self.current, UpdateChannel::Beta);
                self.state = UpdateState::Idle;
                self.available = None;
                self.notes = None;
                self.progress_override = None;
                self.message = None;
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
            channel: self.channel,
            prerelease: is_prerelease(&self.current),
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
            manual: self.manual,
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
        if !is_update_for_channel(self.channel, &self.current, &version)? {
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
        if self.manual {
            return Err(MANUAL_INSTALL_MESSAGE.into());
        }
        if self.state == UpdateState::Downloading {
            return Err("An update is already being downloaded.".into());
        }
        let Some(avail) = self.available.as_deref() else {
            return Err("No update is available to install.".into());
        };
        if !is_update_for_channel(self.channel, &self.current, avail)? {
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
    pub fn new(app: &AppHandle, show_updated_notice: bool, channel: UpdateChannel) -> Self {
        let current = app.package_info().version.to_string();
        let configured = configured_pubkey_from_config(app).is_some_and(|k| is_pubkey_configured(&k));
        // An AppImage is started with the path of its own file in `APPIMAGE`.
        let own_updates =
            installs_its_own_updates(cfg!(target_os = "linux"), std::env::var_os("APPIMAGE").is_some());
        let mut machine = UpdateMachine::new(current, configured)
            .with_channel(channel)
            .with_manual_install(!own_updates);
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
        let mut machine = UpdateMachine::from_mock_value(initial_snapshot.get("update"), &fallback)
            .with_channel(UpdateChannel::from_snapshot(initial_snapshot));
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

/// Configures the official `tauri-plugin-updater` plugin. The default comparator is the Stable
/// rule; every updater Seam builds replaces it with the rule of the chosen channel
/// (see `build_updater`). Only compiled when `real-engine` is enabled.
#[cfg(feature = "real-engine")]
pub fn build_plugin() -> tauri::plugin::TauriPlugin<tauri::Wry, tauri_plugin_updater::Config> {
    tauri_plugin_updater::Builder::new()
        .default_version_comparator(|current, release| {
            channel_accepts(UpdateChannel::Stable, &current, &release.version)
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
/// Builds an updater that reads one manifest and applies the rule of `channel`. The public key
/// and `requireSignedVersion` come from `tauri.conf.json` and are the same for every channel.
fn build_updater(
    app: &AppHandle,
    timeout: Duration,
    channel: UpdateChannel,
    endpoint: &str,
) -> Reply<tauri_plugin_updater::Updater> {
    use tauri_plugin_updater::UpdaterExt;

    let endpoint =
        tauri::Url::parse(endpoint).map_err(|_| "Invalid update endpoint.".to_string())?;
    let builder = app
        .updater_builder()
        .endpoints(vec![endpoint])
        .map_err(|e| describe_updater_error(&e))?
        .version_comparator(move |current, release| {
            channel_accepts(channel, &current, &release.version)
        })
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

/// Records a failed check and returns what the caller should get: the error for a manual check,
/// the unchanged snapshot for a background one.
#[cfg(feature = "real-engine")]
fn check_failed(app: &AppHandle, manual: bool, msg: String) -> Reply<UpdateSnapshot> {
    {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.pending = None;
        inner.machine.finish_check_error(manual, msg.clone());
    }
    crate::bridge::emit_snapshot(app);
    if manual {
        Err(msg)
    } else {
        current_update_snapshot(app)
    }
}

#[cfg(feature = "real-engine")]
pub async fn run_check(app: &AppHandle, manual: bool) -> Reply<UpdateSnapshot> {
    let channel = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.installing || !inner.machine.begin_check(manual)? {
            None
        } else {
            Some(inner.machine.channel())
        }
    };
    let Some(channel) = channel else {
        return current_update_snapshot(app);
    };
    crate::bridge::emit_snapshot(app);

    // Every manifest of the channel is read on its own. One answer is enough: a manifest that is
    // missing or unreachable only counts as a failure when no other manifest answered.
    let mut found = Vec::new();
    let mut answered = false;
    let mut last_error = None;
    for endpoint in channel.endpoints() {
        let updater = match build_updater(app, CHECK_TIMEOUT, channel, endpoint) {
            Ok(u) => u,
            Err(msg) => {
                last_error = Some(msg);
                continue;
            }
        };
        match updater.check().await {
            Ok(Some(update)) => {
                answered = true;
                found.push(update);
            }
            Ok(None) => answered = true,
            Err(err) => last_error = Some(describe_updater_error(&err)),
        }
    }

    // The channel was switched while the manifests were being read: this answer belongs to the
    // old channel. The switch already cleared the state, so leave everything alone.
    if app
        .state::<UpdateController>()
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .machine
        .channel()
        != channel
    {
        return current_update_snapshot(app);
    }

    let newest = newest_candidate(found.iter().map(|u| u.version.as_str()));
    let Some(update) = newest.map(|i| found.swap_remove(i)) else {
        if !answered {
            let msg = last_error.unwrap_or_else(|| "Could not reach the update server.".into());
            return check_failed(app, manual, msg);
        }
        {
            let ctrl = app.state::<UpdateController>();
            let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.machine.finish_check_up_to_date();
            inner.pending = None;
        }
        crate::bridge::emit_snapshot(app);
        return current_update_snapshot(app);
    };

    if let Err(msg) = validate_download_url(update.download_url.as_str()) {
        return check_failed(app, manual, msg);
    }
    let version = update.version.clone();
    let notes = update.body.clone();
    let outcome = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        let outcome = inner.machine.finish_check_available(version, notes);
        inner.pending = (outcome.is_ok() && inner.machine.state() == UpdateState::Available)
            .then_some(update);
        outcome
    };
    if let Err(msg) = outcome {
        return check_failed(app, manual, msg);
    }
    crate::bridge::emit_snapshot(app);
    current_update_snapshot(app)
}

#[cfg(feature = "real-engine")]
pub async fn run_install(app: &AppHandle) -> Reply<()> {
    let (mut update, channel) = {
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
        (pending, inner.machine.channel())
    };

    // Re-verify upgrade monotonicity and HTTPS host before touching the network.
    if let Err(msg) = validate_download_url(update.download_url.as_str()).and_then(|()| {
        let cur = app.package_info().version.to_string();
        if is_update_for_channel(channel, &cur, &update.version)? {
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
    let channel = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.machine.begin_check(manual)? {
            return current_update_snapshot(app);
        }
        inner.machine.channel()
    };
    crate::bridge::emit_snapshot(app);

    tokio::time::sleep(Duration::from_millis(450)).await;

    {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.machine.channel() != channel {
            drop(inner);
            return current_update_snapshot(app);
        }
        // The fake server has a beta of the next version for Beta, the next version for Stable.
        let next_version = next_mock_version(inner.machine.current(), channel);
        let _ = inner.machine.finish_check_available(
            next_version,
            Some(MOCK_NOTES.into()),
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

/// Update notes the fake update server offers, in the short format the release workflow publishes
/// (see the top of CHANGELOG.md).
#[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
const MOCK_NOTES: &str = "\u{2022} Fixed: audio no longer breaks up in long sessions.\n\
\u{2022} Better: the cursor enters at the edge it crossed.\n\
\u{2022} New: Settings shows the update channel.\n\
\n\
Works with 0.8.0 and newer; computers can update one at a time.";

#[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
fn next_mock_patch_version(current: &str) -> String {
    next_mock_version(current, UpdateChannel::Stable)
}

/// The version the fake update server offers: the next patch on Stable, its first beta on Beta.
#[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
fn next_mock_version(current: &str, channel: UpdateChannel) -> String {
    match Version::parse(current.trim_start_matches('v')) {
        Ok(mut v) => {
            v.patch += 1;
            v.pre = match channel {
                UpdateChannel::Stable => semver::Prerelease::EMPTY,
                UpdateChannel::Beta => semver::Prerelease::new("beta.1").expect("valid pre-release"),
            };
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

/// Saves this computer's update channel (`"stable"` or `"beta"`) and drops whatever the old
/// channel had on offer. The UI asks for a check afterwards. Nothing is downloaded or installed
/// here, and a version that is already installed is never replaced by an older one.
#[tauri::command]
pub async fn set_update_channel(channel: String, app: AppHandle) -> Reply<()> {
    let channel = match channel.as_str() {
        "stable" => UpdateChannel::Stable,
        "beta" => UpdateChannel::Beta,
        other => return Err(format!("Unknown update channel: {other}")),
    };
    {
        let ctrl = app.state::<UpdateController>();
        let inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        #[cfg(feature = "real-engine")]
        if inner.installing {
            return Err("An update is being installed. Change the channel after it finishes.".into());
        }
        inner.machine.can_switch_channel()?;
    }
    crate::bridge::save_update_channel(&app, channel.as_setting()).await?;
    {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.machine.switch_channel(channel)? {
            #[cfg(feature = "real-engine")]
            {
                inner.pending = None;
            }
        }
    }
    crate::bridge::emit_snapshot(&app);
    Ok(())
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
    fn version_rule_refuses_downgrades_and_equal_versions_on_both_channels() {
        for channel in [UpdateChannel::Stable, UpdateChannel::Beta] {
            let newer = |cur: &str, cand: &str| is_update_for_channel(channel, cur, cand);
            assert!(newer("0.8.0", "0.8.1").unwrap());
            assert!(newer("0.8.0", "v0.9.0").unwrap());
            assert!(newer("0.8.9", "0.10.0").unwrap());
            assert!(newer("0.8.0", "1.0.0").unwrap());

            // Equal and older versions are refused.
            assert!(!newer("0.8.0", "0.8.0").unwrap());
            assert!(!newer("0.8.1", "0.8.0").unwrap());
            assert!(!newer("1.0.0", "0.9.9").unwrap());

            // A beta build is offered its final version, and never the release before it.
            assert!(newer("0.8.4-beta.2", "0.8.4").unwrap());
            assert!(!newer("0.8.4-beta.2", "0.8.3").unwrap());
            assert!(!newer("0.8.4-beta.2", "0.8.4-beta.2").unwrap());
            assert!(!newer("0.8.4-beta.2", "0.8.4-beta.1").unwrap());

            // Malformed versions fail explicitly.
            assert!(newer("0.8.0", "not-a-version").is_err());
            assert!(newer("bad", "0.8.1").is_err());
        }
    }

    #[test]
    fn only_the_beta_channel_is_offered_pre_releases() {
        let stable = |cur: &str, cand: &str| {
            is_update_for_channel(UpdateChannel::Stable, cur, cand).unwrap()
        };
        let beta =
            |cur: &str, cand: &str| is_update_for_channel(UpdateChannel::Beta, cur, cand).unwrap();

        assert!(!stable("0.8.3", "0.8.4-beta.1"));
        assert!(beta("0.8.3", "0.8.4-beta.1"));

        // Back on Stable with a beta installed: no newer beta, only a higher stable version.
        assert!(!stable("0.8.4-beta.1", "0.8.4-beta.2"));
        assert!(beta("0.8.4-beta.1", "0.8.4-beta.2"));
        assert!(stable("0.8.4-beta.1", "0.8.4"));
        assert!(!stable("0.8.4-beta.1", "0.8.3"));

        // Beta numbers compare as numbers, not as text.
        assert!(beta("0.8.4-beta.9", "0.8.4-beta.10"));
        assert!(!beta("0.8.4-beta.10", "0.8.4-beta.9"));
        // The next version's beta is above this version's release.
        assert!(beta("0.8.4", "0.8.5-beta.1"));
        assert!(!beta("0.8.5", "0.8.5-beta.3"));
    }

    #[test]
    fn channel_setting_is_stable_unless_it_says_beta() {
        assert_eq!(UpdateChannel::default(), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::from_setting(None), UpdateChannel::Stable);
        for unknown in ["", "stable", "Beta", "BETA", " beta", "nightly", "alpha"] {
            assert_eq!(UpdateChannel::from_setting(Some(unknown)), UpdateChannel::Stable, "{unknown:?}");
        }
        assert_eq!(UpdateChannel::from_setting(Some("beta")), UpdateChannel::Beta);

        // What is saved is what is read back.
        for channel in [UpdateChannel::Stable, UpdateChannel::Beta] {
            assert_eq!(UpdateChannel::from_setting(Some(channel.as_setting())), channel);
            assert_eq!(json!(channel), json!(channel.as_setting()));
        }

        // A snapshot from a version without the setting, or with a damaged one, is Stable.
        assert_eq!(UpdateChannel::from_snapshot(&json!({})), UpdateChannel::Stable);
        assert_eq!(UpdateChannel::from_snapshot(&json!({ "options": {} })), UpdateChannel::Stable);
        assert_eq!(
            UpdateChannel::from_snapshot(&json!({ "options": { "updateChannel": 1 } })),
            UpdateChannel::Stable
        );
        assert_eq!(
            UpdateChannel::from_snapshot(&json!({ "options": { "updateChannel": "beta" } })),
            UpdateChannel::Beta
        );
    }

    #[test]
    fn each_channel_reads_its_own_manifests() {
        // Stable reads the latest released version.
        assert_eq!(UpdateChannel::Stable.endpoints(), [STABLE_ENDPOINT]);
        // Beta reads the beta manifest and the stable one, so it is never behind Stable.
        assert_eq!(UpdateChannel::Beta.endpoints(), [BETA_ENDPOINT, STABLE_ENDPOINT]);

        for endpoint in UpdateChannel::Beta.endpoints() {
            let url = tauri::Url::parse(endpoint).unwrap();
            assert_eq!(url.scheme(), "https");
            assert_eq!(url.host_str(), Some("github.com"));
            assert!(url.path().starts_with("/seam-app/Seam/releases/"));
            assert!(url.query().is_none(), "no per-device parameters");
        }
        // The second generation of manifests. The names `latest.json` and `beta.json` belong to
        // 0.8.4 and older and carry links this build refuses.
        assert!(STABLE_ENDPOINT.ends_with("/releases/latest/download/latest-v2.json"));
        assert!(BETA_ENDPOINT.ends_with("/releases/download/update-channel/beta-v2.json"));
    }

    /// The address of the public repository when 0.8.0 to 0.8.4 were built. Needed here only to
    /// prove that those versions can still update; nothing in the app uses it.
    const LEGACY_084_GITHUB_PATH_PREFIX: &str = "/zrscom/Seam/releases/download/";

    /// The download-address check of Seam 0.8.4, copied from `validate_download_url` at tag
    /// `v0.8.4` (0.8.0 to 0.8.3 have the same function and the same prefix). Installed copies
    /// cannot change, so this copy must not either: it is what the legacy manifests are for.
    fn validate_download_url_as_0_8_4(raw: &str) -> Result<(), String> {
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
            if !url.path().starts_with(LEGACY_084_GITHUB_PATH_PREFIX) {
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

    /// `OWNER/REPO` from a `/OWNER/REPO/releases/download/` prefix.
    fn repo_of_prefix(prefix: &str) -> &str {
        prefix
            .strip_prefix('/')
            .and_then(|p| p.strip_suffix("/releases/download/"))
            .expect("a release download prefix")
    }

    /// The value of `LEGACY_RELEASES_REPO` in the release workflow: the repository name it writes
    /// into the download links of `latest.json` and `beta.json`.
    fn workflow_legacy_repo() -> &'static str {
        include_str!("../../../.github/workflows/release.yml")
            .lines()
            .find_map(|line| line.strip_prefix("  LEGACY_RELEASES_REPO:"))
            .expect("release.yml sets LEGACY_RELEASES_REPO")
            .trim()
    }

    /// The download links the release workflow writes for one release (see
    /// `scripts/release-manifests.py`, whose own test pins this form).
    fn manifest_links(repo: &str, version: &str) -> [String; 2] {
        let base = format!("https://github.com/{repo}/releases/download/v{version}");
        [
            format!("{base}/Seam_{version}_x64-setup.exe"),
            format!("{base}/Seam_{version}_universal.app.tar.gz"),
        ]
    }

    #[test]
    fn installs_up_to_0_8_4_accept_the_legacy_manifest_and_refuse_the_new_one() {
        let legacy_repo = workflow_legacy_repo();
        // The workflow writes exactly the repository name that 0.8.4 and older accept.
        assert_eq!(legacy_repo, repo_of_prefix(LEGACY_084_GITHUB_PATH_PREFIX));

        for version in ["0.8.5", "0.8.6-beta.1"] {
            // `latest.json` and `beta.json`: accepted, so the update is offered and downloaded.
            for link in manifest_links(legacy_repo, version) {
                assert_eq!(validate_download_url_as_0_8_4(&link), Ok(()), "{link}");
            }
            // What the workflow would write without the legacy generation, and what
            // `latest-v2.json` holds: refused. This is the failure the two generations prevent.
            for link in manifest_links(repo_of_prefix(ALLOWED_GITHUB_PATH_PREFIX), version) {
                assert_eq!(
                    validate_download_url_as_0_8_4(&link),
                    Err("Update download URL points outside the Seam releases repository.".into()),
                    "{link}"
                );
            }
        }
    }

    #[test]
    fn this_build_accepts_the_v2_manifest_and_refuses_the_legacy_one() {
        let repo = repo_of_prefix(ALLOWED_GITHUB_PATH_PREFIX);
        // The manifests this build reads are in the repository its downloads are limited to.
        for endpoint in [STABLE_ENDPOINT, BETA_ENDPOINT] {
            assert!(endpoint.starts_with(&format!("https://github.com/{repo}/releases/")));
        }
        assert_ne!(repo, workflow_legacy_repo());

        for version in ["0.8.6", "0.8.6-beta.1"] {
            for link in manifest_links(repo, version) {
                assert_eq!(validate_download_url(&link), Ok(()), "{link}");
            }
            // A legacy manifest handed to this build by mistake is refused: the old address is
            // not on the allowlist of 0.8.5 and newer.
            for link in manifest_links(workflow_legacy_repo(), version) {
                assert!(validate_download_url(&link).is_err(), "{link}");
            }
        }
    }

    #[test]
    fn the_highest_version_among_the_manifests_wins() {
        assert_eq!(newest_candidate([]), None);
        assert_eq!(newest_candidate(["0.8.5-beta.1"]), Some(0));
        // A beta of the next version beats the current release.
        assert_eq!(newest_candidate(["0.8.5-beta.1", "0.8.4"]), Some(0));
        // A release beats its own betas: a stale beta manifest cannot hold Beta users back.
        assert_eq!(newest_candidate(["0.8.4-beta.3", "0.8.4"]), Some(1));
        assert_eq!(newest_candidate(["0.8.4-beta.9", "0.8.4-beta.10"]), Some(1));
        // The same version in both manifests: the first one.
        assert_eq!(newest_candidate(["0.8.4", "v0.8.4"]), Some(0));
        // Unreadable versions are never picked.
        assert_eq!(newest_candidate(["latest", "0.8.4"]), Some(1));
        assert_eq!(newest_candidate(["latest"]), None);
    }

    #[test]
    fn switching_the_channel_drops_what_the_old_channel_offered() {
        let base = json!({ "space": null });
        let mut m = UpdateMachine::new("0.8.4", true);
        assert_eq!(m.channel(), UpdateChannel::Stable);
        assert_eq!(m.snapshot(&base).channel, UpdateChannel::Stable);
        assert!(!m.snapshot(&base).prerelease);

        // On Stable a beta is not an update at all.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.5-beta.1".into(), None).unwrap();
        assert_eq!(m.state(), UpdateState::Idle);
        assert_eq!(m.available(), None);

        // On Beta it is.
        assert_eq!(m.switch_channel(UpdateChannel::Beta), Ok(true));
        assert_eq!(m.switch_channel(UpdateChannel::Beta), Ok(false));
        assert_eq!(m.snapshot(&base).channel, UpdateChannel::Beta);
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.5-beta.1".into(), Some("Test build".into()))
            .unwrap();
        assert_eq!(m.state(), UpdateState::Available);

        // Going back to Stable withdraws the offer, and it cannot be installed any more.
        assert_eq!(m.switch_channel(UpdateChannel::Stable), Ok(true));
        assert_eq!(m.state(), UpdateState::Idle);
        assert_eq!(m.available(), None);
        assert!(m.begin_download().is_err());

        // A check that was running when the channel changed is forgotten as well.
        assert_eq!(m.begin_check(true), Ok(true));
        assert_eq!(m.state(), UpdateState::Checking);
        assert_eq!(m.switch_channel(UpdateChannel::Beta), Ok(true));
        assert_eq!(m.state(), UpdateState::Idle);

        // Not while an update is being downloaded or waits for its restart.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.5-beta.1".into(), None).unwrap();
        m.begin_download().unwrap();
        assert!(m.switch_channel(UpdateChannel::Stable).is_err());
        assert_eq!(m.channel(), UpdateChannel::Beta);
        m.record_download_progress(10, Some(10));
        m.mark_ready();
        assert!(m.switch_channel(UpdateChannel::Stable).is_err());
        assert_eq!(m.available(), Some("0.8.5-beta.1"));
        // Choosing the channel that is already set is always fine.
        assert_eq!(m.switch_channel(UpdateChannel::Beta), Ok(false));
    }

    #[test]
    fn a_beta_build_on_stable_waits_for_a_higher_stable_version() {
        let base = json!({ "space": null });
        let mut m = UpdateMachine::new("0.8.5-beta.2", true);
        assert!(m.snapshot(&base).prerelease);
        assert_eq!(m.channel(), UpdateChannel::Stable);

        // The newest stable version is older than the installed beta: nothing is offered.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.4".into(), None).unwrap();
        assert_eq!(m.state(), UpdateState::Idle);
        assert_eq!(m.available(), None);

        // A newer beta is not offered on Stable either.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.5-beta.3".into(), None).unwrap();
        assert_eq!(m.available(), None);

        // The final version is.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.5".into(), None).unwrap();
        assert_eq!(m.state(), UpdateState::Available);
        assert_eq!(m.available(), Some("0.8.5"));
    }

    #[test]
    fn mock_update_server_offers_a_beta_only_on_the_beta_channel() {
        assert_eq!(next_mock_version("0.8.4", UpdateChannel::Stable), "0.8.5");
        assert_eq!(next_mock_version("0.8.4", UpdateChannel::Beta), "0.8.5-beta.1");
        assert!(is_prerelease("0.8.5-beta.1"));
        assert!(is_prerelease("v0.8.5-beta.1"));
        assert!(!is_prerelease("0.8.5"));
        assert!(!is_prerelease("not-a-version"));
        for channel in [UpdateChannel::Stable, UpdateChannel::Beta] {
            let offered = next_mock_version("0.8.4", channel);
            assert!(is_update_for_channel(channel, "0.8.4", &offered).unwrap());
        }
    }

    #[test]
    fn download_url_validation_requires_https_and_exact_github_release_hosts() {
        assert!(validate_download_url(
            "https://github.com/seam-app/Seam/releases/download/v0.8.1/Seam_0.8.1_x64-setup.exe"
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
            "http://github.com/seam-app/Seam/releases/download/v0.8.1/Seam.exe"
        )
        .is_err());
        assert!(validate_download_url("https://evil.example/Seam.exe").is_err());
        assert!(validate_download_url(
            "https://user:pass@github.com/seam-app/Seam/releases/download/v0.8.1/Seam.exe"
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
    fn a_copy_installed_from_a_linux_package_announces_updates_and_installs_none() {
        // Windows and macOS: as before. Linux: only the AppImage updates itself.
        assert!(installs_its_own_updates(false, false));
        assert!(installs_its_own_updates(true, true));
        assert!(!installs_its_own_updates(true, false));

        let base = json!({ "space": null });
        let mut m = UpdateMachine::new("0.8.5", true).with_manual_install(true);
        assert_eq!(m.begin_check(false), Ok(true));
        m.finish_check_available("0.8.6".into(), Some("notes".into())).unwrap();
        let snap = m.snapshot(&base);
        // The person is told that a new version exists...
        assert_eq!(snap.state, UpdateState::Available);
        assert_eq!(snap.available.as_deref(), Some("0.8.6"));
        assert!(snap.manual);
        assert_eq!(serde_json::to_value(&snap).unwrap()["manual"], json!(true));
        // ...and nothing is downloaded or installed, whatever asks for it.
        assert_eq!(m.begin_download(), Err(MANUAL_INSTALL_MESSAGE.to_string()));
        assert_eq!(m.state(), UpdateState::Available);

        // The same steps on every other copy start the download, as before.
        let mut m = UpdateMachine::new("0.8.5", true);
        assert_eq!(m.begin_check(false), Ok(true));
        m.finish_check_available("0.8.6".into(), None).unwrap();
        assert!(!m.snapshot(&base).manual);
        assert_eq!(m.begin_download(), Ok(()));
        // A snapshot written before this field existed reads as "updates itself".
        let old: UpdateSnapshot = serde_json::from_value(json!({
            "current": "0.8.5", "configured": true, "available": null, "notes": null,
            "state": "idle", "progress": null, "message": null,
            "interrupts": serde_json::to_value(m.snapshot(&base).interrupts).unwrap(),
        }))
        .unwrap();
        assert!(!old.manual);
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
            json!([STABLE_ENDPOINT]),
            "updater endpoint must point to the public repository latest-v2.json"
        );
        // One key and one signature rule for every channel: nothing channel-specific is in the
        // config, and the runtime only replaces the endpoint and the version comparator.
        assert_eq!(updater["requireSignedVersion"], json!(true));
        assert!(is_pubkey_configured(updater["pubkey"].as_str().unwrap()));
        for unsafe_key in [
            "dangerousInsecureTransportProtocol",
            "dangerousAcceptInvalidCerts",
            "dangerousAcceptInvalidHostnames",
        ] {
            assert!(updater.get(unsafe_key).is_none(), "{unsafe_key} must stay unset");
        }
        // The version in the config must be one the release workflow accepts:
        // `X.Y.Z` or `X.Y.Z-beta.N`.
        let version = Version::parse(conf["version"].as_str().unwrap()).expect("valid SemVer");
        assert!(version.build.is_empty());
        if !version.pre.is_empty() {
            let pre = version.pre.as_str();
            let number = pre.strip_prefix("beta.").expect("pre-release must be beta.N");
            assert!(number.parse::<u32>().is_ok_and(|n| n > 0), "pre-release must be beta.N");
        }
        assert_eq!(updater["windows"]["installMode"], json!("passive"));
        assert_eq!(conf["bundle"]["windows"]["nsis"]["installMode"], json!("currentUser"));

        let mock: Value = serde_json::from_str(include_str!("mock-space.json"))
            .expect("valid mock-space.json");
        let update_snap: UpdateSnapshot = serde_json::from_value(mock["update"].clone())
            .expect("mock-space.json update block matches UpdateSnapshot contract");
        assert!(update_snap.configured);
        assert_eq!(update_snap.state, UpdateState::Available);
        assert_eq!(update_snap.channel, UpdateChannel::Stable);
        assert!(!update_snap.prerelease);
        assert!(is_update_for_channel(
            UpdateChannel::Stable,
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
            ("beta-build", UpdateState::Idle),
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
            if preset == "beta-build" {
                assert!(snap.prerelease);
            }
            if preset == "unconfigured" {
                assert!(!snap.configured);
            }
        }
    }
}
