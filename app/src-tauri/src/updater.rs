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
use crate::update_attempt::{
    self, AttemptOutcome, BlockCode, ExeKind, FailureReason, LogRow, UpdateFailure,
};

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
    /// An update that was started and did not take: Seam closed for it (or could not start the
    /// installer) and the old version runs again. `null` at every other time. Set once, at the
    /// start after the attempt; it stays until the person dismisses it or starts an update again.
    #[serde(default)]
    pub failed: Option<UpdateFailure>,
    /// With `state` = `"error"` after an install that Windows refused before Seam closed: what
    /// kind of refusal it was. `null` for every other error and in every other state. Seam is
    /// still running and unchanged when this is set.
    #[serde(default)]
    pub blocked: Option<BlockCode>,
    /// This version was refused before and the window has already shown that refusal.
    #[serde(default)]
    pub blocked_known: bool,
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
    /// The version being installed. Markers of 0.8.6-beta.3 and older do not have it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_version: Option<String>,
    /// Set when the installer could not be started and Seam restarted itself to say so: a
    /// fixed word or an error number, never a path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_error: Option<String>,
}

/// Result of consuming any pending post-update restart marker on startup.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StartupUpdateEffect {
    /// True if the previous process was hidden in the tray when the update restarted it.
    pub start_hidden: bool,
    /// True if a newer version runs than the one that initiated the update.
    pub show_updated_notice: bool,
    /// The update that was started and is not the running version.
    pub failure: Option<UpdateFailure>,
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

/// Reads and deletes any one-shot restart marker from `config_dir/update-restart.json`, judges
/// the update it belongs to and writes the result to the update log.
///
/// The marker is written right before Seam closes for an update and at no other time, so an
/// ordinary start, a crash and a version installed by hand find none and say nothing. Because it
/// is deleted here, a failed update is reported at one start only.
pub fn consume_restart_marker(
    config_dir: &Path,
    current_version: &str,
    exe: ExeKind,
) -> StartupUpdateEffect {
    let path = config_dir.join(UPDATE_RESTART_MARKER_FILE);
    let Ok(bytes) = std::fs::read(&path) else {
        return StartupUpdateEffect::default();
    };
    let _ = std::fs::remove_file(&path);
    let Ok(marker) = serde_json::from_slice::<RestartMarker>(&bytes) else {
        return StartupUpdateEffect::default();
    };
    let outcome = update_attempt::judge_attempt(
        &marker.from_version,
        marker.to_version.as_deref(),
        marker.launch_error.is_some(),
        current_version,
    );
    let event = match &outcome {
        AttemptOutcome::Applied => "applied",
        AttemptOutcome::Failed { reason: FailureReason::NotApplied, .. } => "not-applied",
        // The row for a failed launch was written when it happened.
        AttemptOutcome::Failed { reason: FailureReason::LaunchFailed, .. } => "",
        AttemptOutcome::Quiet => "",
    };
    if !event.is_empty() {
        update_attempt::append_log(
            config_dir,
            &LogRow {
                event,
                from: &marker.from_version,
                to: marker.to_version.as_deref().unwrap_or(""),
                running: current_version,
                exe,
                elevated: None,
                detail: "",
            },
        );
    }
    let failure = match &outcome {
        AttemptOutcome::Failed { to, reason } => {
            eprintln!(
                "Update to {to} did not take: Seam {} is still running ({}, {reason:?}).",
                current_version.trim(),
                exe.as_str()
            );
            Some(UpdateFailure {
                to: to.clone(),
                reason: *reason,
                code: marker.launch_error.as_deref().map(BlockCode::from_detail),
                exe: exe.as_str().to_string(),
                download_url: update_attempt::download_page(to),
            })
        }
        _ => None,
    };
    StartupUpdateEffect {
        start_hidden: marker.hidden,
        show_updated_notice: outcome == AttemptOutcome::Applied,
        failure,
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

/// A local UI hint only. Never persist a download URL, signature or installer here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Refusal {
    version: String,
    code: BlockCode,
    seen: bool,
}

#[cfg(any(test, all(windows, feature = "real-engine")))]
fn open_refusal(path: &Path) -> Option<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    // Open the entry itself and check that same handle. A separate path check
    // could race a replacement before the read.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path).ok()?;
    let meta = file.metadata().ok()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return None;
        }
    }
    (meta.is_file() && meta.len() <= 1024).then_some(file)
}

/// Update check and installation lifecycle. No persistence unless a path is supplied.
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
    failed: Option<UpdateFailure>,
    blocked: Option<BlockCode>,
    blocked_known: bool,
    refusal: Option<Refusal>,
    refusal_path: Option<PathBuf>,
    check_id: u64,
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
            failed: None,
            blocked: None,
            blocked_known: false,
            refusal: None,
            refusal_path: None,
            check_id: 0,
        }
    }

    #[cfg(any(test, all(windows, feature = "real-engine")))]
    fn load_refusal(&mut self, dir: &Path) {
        let path = dir.join("update-refusal.json");
        self.refusal = open_refusal(&path)
            .and_then(|f| serde_json::from_reader::<_, Refusal>(std::io::Read::take(f, 1024)).ok())
            .filter(|r| {
                r.code.remember_refusal()
                    && is_update_for_channel(UpdateChannel::Beta, &self.current, &r.version) == Ok(true)
            });
        self.refusal_path = Some(path);
        // A handoff marker takes precedence even if removing the old hint failed.
        if self.failed.is_some() {
            self.remember(None);
        }
    }

    fn remember(&mut self, refusal: Option<Refusal>) {
        if self.refusal == refusal {
            return;
        }
        self.refusal = refusal;
        let Some(path) = &self.refusal_path else { return };
        // Best effort. An unwritable config folder must never prevent a retry or shutdown.
        if let Some(r) = &self.refusal {
            // Replace the directory entry, never truncate an existing file through a link.
            let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
            if let Ok(file) = std::fs::File::create_new(&temp) {
                if serde_json::to_writer(file, r).is_err() || std::fs::rename(&temp, path).is_err() {
                    let _ = std::fs::remove_file(temp);
                }
            }
        } else {
            let _ = std::fs::remove_file(path);
        }
    }

    // Keep the current snapshot fresh. Only a subsequent matching check can quiet it.
    #[cfg(any(test, windows, not(feature = "real-engine")))]
    fn note_visibility(&mut self, visible: bool) {
        if !visible || self.state != UpdateState::Error || self.failed.is_some() {
            return;
        }
        if let Some(r) = &self.refusal {
            if !r.seen && Some(r.code) == self.blocked && Some(&r.version) == self.available.as_ref() {
                self.remember(Some(Refusal { seen: true, ..r.clone() }));
            }
        }
    }

    /// The update that was started before this start and did not take, or `None`.
    pub fn set_failure(&mut self, failure: Option<UpdateFailure>) {
        self.failed = failure;
    }

    pub fn failure(&self) -> Option<&UpdateFailure> {
        self.failed.as_ref()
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
        self.check_id = self.check_id.wrapping_add(1);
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
        let mut machine = Self {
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
            failed: serde_json::from_value(v["failed"].clone()).ok().flatten(),
            blocked: serde_json::from_value(v["blocked"].clone()).ok().flatten(),
            ..Self::new(fallback_version, true)
        };
        if let Some(code) = machine.blocked.filter(|_| state == UpdateState::Error) {
            machine.fail_install_blocked(code);
            machine.note_visibility(v["blockedKnown"] == true);
            machine.blocked_known = machine.refusal.as_ref().is_some_and(|r| r.seen);
        }
        machine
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
            // The start after an update that closed Seam and left the old version running.
            "failed" | "launch-failed" => {
                let to = next_mock_patch_version(&self.current);
                self.configured = true;
                self.state = UpdateState::Idle;
                self.available = None;
                self.notes = None;
                self.progress_override = None;
                self.message = None;
                let launch = !preset.trim().eq_ignore_ascii_case("failed");
                self.failed = Some(UpdateFailure {
                    download_url: update_attempt::download_page(&to),
                    to,
                    reason: if launch {
                        FailureReason::LaunchFailed
                    } else {
                        FailureReason::NotApplied
                    },
                    code: launch.then_some(BlockCode::Other),
                    exe: ExeKind::Default.as_str().to_string(),
                });
            }
            // Windows refused the installer before Seam closed: Seam is still running.
            "blocked" | "blocked-policy" | "blocked-known" => {
                let code = if preset.trim().eq_ignore_ascii_case("blocked-policy") {
                    BlockCode::Policy
                } else {
                    BlockCode::SmartAppControl
                };
                self.configured = true;
                self.failed = None;
                self.available = Some(next_mock_patch_version(&self.current));
                self.notes = None;
                self.fail_install_blocked(code);
                self.blocked_known = preset.trim().eq_ignore_ascii_case("blocked-known");
                self.note_visibility(self.blocked_known);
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

    #[cfg(any(test, not(feature = "real-engine")))]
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
        let blocked = self.blocked.filter(|_| self.state == UpdateState::Error && self.available.is_some());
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
            failed: self.failed.clone(),
            blocked,
            blocked_known: blocked.is_some() && self.blocked_known && self.failed.is_none(),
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
        self.check_id = self.check_id.wrapping_add(1);
        // A silent check can run while the person retries the current offer.
        let quiet = self.state == UpdateState::Available || self.blocked.is_some_and(BlockCode::remember_refusal);
        if manual || !quiet {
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
        self.blocked = None;
        self.blocked_known = false;
        if let (Some(r), Some(next)) = (&self.refusal, &self.available) {
            if r.version == *next {
                self.state = UpdateState::Error;
                self.blocked = Some(r.code);
                self.blocked_known = r.seen;
                self.message = Some(r.code.message().into());
            } else if is_update_for_channel(UpdateChannel::Beta, &r.version, next) == Ok(true) {
                self.remember(None);
            }
        }
        Ok(())
    }

    pub fn finish_check_up_to_date(&mut self) {
        self.blocked = None;
        self.blocked_known = false;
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
        if let Some(code) = self.blocked.filter(|code| code.remember_refusal()) {
            self.state = UpdateState::Error;
            self.message = Some(code.message().into());
            return;
        }
        self.blocked = None;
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

    /// Commit a check and its verified offer under the same lock. A retry or channel
    /// change during a quiet check invalidates even a successful late response.
    #[cfg(any(test, feature = "real-engine"))]
    fn complete_check<T>(
        &mut self,
        id: u64,
        manual: bool,
        pending: &mut Option<T>,
        result: Result<Option<T>, String>,
        partial: bool,
        describe: impl FnOnce(&T) -> (String, Option<String>),
    ) -> Result<(), String> {
        if id != self.check_id {
            return Ok(());
        }
        let result = result.and_then(|offer| {
            let offer = offer.map(|update| {
                let (version, notes) = describe(&update);
                (update, version, notes)
            });
            // A surviving manifest cannot withdraw a refused offer from the missing one.
            // It can still confirm the same version or advertise a newer one.
            if partial && pending.is_some() && self.blocked.is_some_and(BlockCode::remember_refusal) {
                if let Some(current) = self.available.as_deref() {
                    let replaces = offer.as_ref().is_some_and(|(_, next, _)| {
                        current == next || is_update_for_channel(self.channel, current, next) == Ok(true)
                    });
                    if !replaces {
                        return Err("Could not check all update sources.".into());
                    }
                }
            }
            if let Some((update, version, notes)) = offer {
                self.finish_check_available(version, notes)?;
                // A refused version is still an offer, including after a restart.
                *pending = self.available.is_some().then_some(update);
            } else {
                self.finish_check_up_to_date();
                *pending = None;
            }
            Ok(())
        });
        if let Err(msg) = result {
            self.finish_check_error(manual, msg.clone());
            if self.blocked.is_none() {
                *pending = None;
            }
            if manual {
                return Err(msg);
            }
        }
        Ok(())
    }

    // Compare under the same lock that selects the installer. The page may still be
    // showing an older snapshot when a background check replaces the offer.
    fn begin_install(&mut self, expected_version: &str) -> Result<(), String> {
        if self.available.as_deref() != Some(expected_version) {
            return Err("The update changed. Review the current offer and try again.".into());
        }
        #[cfg(not(feature = "real-engine"))]
        if self.state == UpdateState::Ready {
            return Ok(());
        }
        self.begin_download()
    }

    fn begin_download(&mut self) -> Result<(), String> {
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
        self.check_id = self.check_id.wrapping_add(1);
        self.state = UpdateState::Downloading;
        self.downloaded_bytes = 0;
        self.total_bytes = None;
        self.progress_override = None;
        self.message = None;
        // A new attempt: what is said from here on is about this one.
        self.failed = None;
        self.blocked = None;
        self.blocked_known = false;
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

    pub fn fail_install(&mut self, message: String) {
        // Keep `available` and `notes` so the UI can offer Retry.
        self.state = UpdateState::Error;
        self.downloaded_bytes = 0;
        self.total_bytes = None;
        self.progress_override = None;
        self.message = Some(message);
        self.blocked = None;
        self.blocked_known = false;
    }

    /// Windows refused to run the installer while Seam was still open. The update stays on
    /// offer; the error says what kind of refusal it was.
    pub fn fail_install_blocked(&mut self, code: BlockCode) {
        self.fail_install(code.message().into());
        self.blocked = Some(code);
        self.remember(self.available.as_ref().filter(|_| code.remember_refusal()).map(|version| {
            Refusal { version: version.clone(), code, seen: false }
        }));
    }

    /// The installer was accepted. Even if the old version comes back, it can try again.
    #[cfg(any(test, windows, not(feature = "real-engine")))]
    fn installer_accepted(&mut self) {
        self.remember(None);
    }

    #[cfg(any(test, all(feature = "mock-engine", not(feature = "real-engine"))))]
    pub fn finish_mock_install(&mut self) {
        self.installer_accepted();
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
    /// Windows: the hook that runs right before the installer is started has begun. From then
    /// on the engine is stopped and the tray icon is gone, so a failure cannot simply be shown
    /// in this process any more.
    #[cfg(feature = "real-engine")]
    handoff_started: bool,
}

/// Tauri-managed updater controller coordinating checks, downloads, and safe installs.
pub struct UpdateController {
    inner: Mutex<ControllerInner>,
}

impl UpdateController {
    #[cfg(feature = "real-engine")]
    pub fn new(app: &AppHandle, startup: &StartupUpdateEffect, channel: UpdateChannel) -> Self {
        let current = app.package_info().version.to_string();
        let configured = configured_pubkey_from_config(app).is_some_and(|k| is_pubkey_configured(&k));
        // An AppImage is started with the path of its own file in `APPIMAGE`.
        let own_updates =
            installs_its_own_updates(cfg!(target_os = "linux"), std::env::var_os("APPIMAGE").is_some());
        let mut machine = UpdateMachine::new(current, configured)
            .with_channel(channel)
            .with_manual_install(!own_updates);
        machine.set_updated_notice(startup.show_updated_notice);
        machine.set_failure(startup.failure.clone());
        #[cfg(windows)]
        machine.load_refusal(&config_dir_for_marker());
        Self {
            inner: Mutex::new(ControllerInner {
                machine,
                pending: None,
                installing: false,
                handoff_started: false,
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

    /// Forgets the update that did not take. Returns `false` when there was none.
    pub fn dismiss_failure(&self) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let had = inner.machine.failure().is_some();
        inner.machine.set_failure(None);
        had
    }

    /// The page to install the failed update from by hand, or the page of the newest release.
    pub fn download_page(&self) -> String {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match (inner.machine.failure(), inner.machine.available.as_deref()) {
            (Some(failure), _) => failure.download_url.clone(),
            (None, Some(version)) => update_attempt::download_page(version),
            (None, None) => update_attempt::download_page(&inner.machine.current),
        }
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
    consume_restart_marker(&dir, &current, update_attempt::current_exe_kind())
}

/// The version being installed and whether Seam runs as administrator, for the marker and the
/// update log.
#[cfg(feature = "real-engine")]
fn attempt_facts(app: &AppHandle) -> (Option<String>, Option<bool>) {
    let to = app
        .state::<UpdateController>()
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .machine
        .available
        .clone();
    let elevated = app
        .try_state::<crate::bridge::Bridge>()
        .and_then(|bridge| bridge.snapshot().ok())
        .and_then(|snapshot| snapshot["permissions"]["elevated"].as_bool());
    (to, elevated)
}

/// Writes one row about the update in progress to the update log.
#[cfg(feature = "real-engine")]
fn log_attempt(app: &AppHandle, event: &str, to: Option<&str>, elevated: Option<bool>, detail: &str) {
    let dir = config_dir_for_marker();
    if dir.as_os_str().is_empty() {
        return;
    }
    let current = app.package_info().version.to_string();
    update_attempt::append_log(
        &dir,
        &LogRow {
            event,
            from: &current,
            to: to.unwrap_or(""),
            running: &current,
            exe: update_attempt::current_exe_kind(),
            elevated,
            detail,
        },
    );
}

/// Saves the restart marker and a row of the update log: `start` right before Seam closes for an
/// update, or `launch-failed` (with `launch_error`) when the installer could not be started.
#[cfg(feature = "real-engine")]
fn save_restart_marker_for_app(app: &AppHandle, launch_error: Option<&str>) {
    let dir = config_dir_for_marker();
    if dir.as_os_str().is_empty() {
        return;
    }
    let (to, elevated) = attempt_facts(app);
    let hidden = app
        .get_webview_window("main")
        .and_then(|w| w.is_visible().ok())
        .map(|visible| !visible)
        .unwrap_or(false);
    let marker = RestartMarker {
        from_version: app.package_info().version.to_string(),
        // A failed launch comes back with its window open: there is something to read.
        hidden: hidden && launch_error.is_none(),
        to_version: to.clone(),
        launch_error: launch_error.map(ToString::to_string),
    };
    write_restart_marker(&dir, &marker);
    match launch_error {
        None => log_attempt(app, "start", to.as_deref(), elevated, ""),
        Some(detail) => log_attempt(app, "launch-failed", to.as_deref(), elevated, detail),
    }
}

/// A short word for the update log about why an install step failed: an error number or a kind,
/// never the text of the error (which may hold a path).
#[cfg(feature = "real-engine")]
fn error_detail(err: &tauri_plugin_updater::Error) -> String {
    match err {
        tauri_plugin_updater::Error::Io(io) => match io.raw_os_error() {
            Some(code) => format!("os-error-{code}"),
            None => format!("io-{:?}", io.kind()),
        },
        _ => "other".into(),
    }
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
        // This hook serves the plugin's own start of the installer, which is used only for an
        // update that is not a plain program file (see `install_on_windows`).
        let app_for_exit = app.clone();
        builder.on_before_exit(move || {
            begin_windows_handoff(&app_for_exit);
            // Persist visibility, both versions and the log row before exiting into NSIS.
            save_restart_marker_for_app(&app_for_exit, None);
            // Always stop the engine cleanly (return cursor, release held keys, unmute speakers,
            // cancel transfers, flush config) before handing off to the NSIS installer and exiting.
            crate::shutdown_engine(&app_for_exit);
            app_for_exit.cleanup_before_exit();
        })
    };
    builder.build().map_err(|e| describe_updater_error(&e))
}

/// Called after presenting a refusal and when a hidden window returns to the foreground.
#[cfg(all(windows, feature = "real-engine"))]
pub(crate) fn note_visible_refusal(app: &AppHandle) {
    let Some(ctrl) = app.try_state::<UpdateController>() else { return };
    let visible = app.get_webview_window("main")
        .is_some_and(|w| matches!(w.is_visible(), Ok(true)) && matches!(w.is_minimized(), Ok(false)));
    if visible {
        ctrl.inner.lock().unwrap_or_else(|e| e.into_inner()).machine.note_visibility(true);
    }
}

#[cfg(feature = "real-engine")]
pub async fn run_check(app: &AppHandle, manual: bool) -> Reply<UpdateSnapshot> {
    let check = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.installing || !inner.machine.begin_check(manual)? {
            None
        } else {
            Some((inner.machine.channel(), inner.machine.check_id))
        }
    };
    let Some((channel, id)) = check else {
        return current_update_snapshot(app);
    };
    crate::bridge::emit_snapshot(app);

    // One answer can announce an update. A partial answer cannot withdraw a pending retry.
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

    let partial = answered && last_error.is_some();
    let result = match newest_candidate(found.iter().map(|u| u.version.as_str())) {
        Some(i) => {
            let update = found.swap_remove(i);
            validate_download_url(update.download_url.as_str()).map(|()| Some(update))
        }
        None if answered => Ok(None),
        None => Err(last_error.unwrap_or_else(|| "Could not reach the update server.".into())),
    };
    let outcome = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ControllerInner { machine, pending, .. } = &mut *inner;
        machine.complete_check(id, manual, pending, result, partial, |u| (u.version.clone(), u.body.clone()))
    };
    crate::bridge::emit_snapshot(app);
    #[cfg(windows)]
    note_visible_refusal(app);
    outcome?;
    current_update_snapshot(app)
}

#[cfg(feature = "real-engine")]
pub async fn run_install(app: &AppHandle, expected_version: &str) -> Reply<()> {
    let (mut update, channel) = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.installing {
            return Err("An update is already being installed.".into());
        }
        inner.machine.begin_install(expected_version)?;
        let Some(pending) = inner.pending.clone().filter(|u| Some(&u.version) == inner.machine.available.as_ref()) else {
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
    // - Windows: `install_on_windows` first asks Windows whether it will run the verified
    //   installer. Only then does it write the restart marker, stop the engine and start the
    //   passive NSIS updater (`/P /UPDATE /R`), and it exits once the installer is seen running.
    // - macOS: `update.install()` atomically swaps `/Applications/Seam.app` and returns `Ok(())`;
    //   only after it succeeds do we save the restart marker, shut down the engine, and call
    //   `app.restart()`.
    #[cfg(windows)]
    let install_join = {
        let app_for_install = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            install_on_windows(&app_for_install, &update, &bytes)
        })
        .await
    };
    #[cfg(not(windows))]
    let install_join = tauri::async_runtime::spawn_blocking(move || {
        update.install(&bytes).map_err(|err| InstallFailure::from_plugin(&err))
    })
    .await;
    let failure = match install_join {
        Ok(Ok(())) => None,
        Ok(Err(failure)) => Some(failure),
        Err(e) => Some(InstallFailure {
            message: format!("Update installer task failed: {e}"),
            detail: "task-failed".into(),
            blocked: None,
        }),
    };

    if let Some(InstallFailure { message: msg, detail, blocked }) = failure {
        let handoff_started = app
            .state::<UpdateController>()
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .handoff_started;
        if handoff_started {
            // Windows: the engine is already stopped and the tray icon removed, and then the
            // installer could not be let run (or the shutdown itself failed). This process
            // can no longer work as Seam, and closing it would be the silent failure this code
            // exists to end. Start Seam again; the marker makes the new process say what
            // happened and offer the way out.
            save_restart_marker_for_app(app, Some(&detail));
            restart_after_failed_handoff(app);
        }
        let (to, elevated) = attempt_facts(app);
        let event = if blocked.is_some() { "blocked" } else { "install-failed" };
        log_attempt(app, event, to.as_deref(), elevated, &detail);
        eprintln!("Update not installed ({event}, {detail}); Seam keeps running.");
        match blocked {
            Some(code) => finish_install_blocked(app, code),
            None => finish_install_error(app, msg.clone()),
        }
        return Err(msg);
    }

    #[cfg(not(windows))]
    {
        save_restart_marker_for_app(app, None);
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

/// Why an install step ended without the update being handed to the installer.
#[cfg(feature = "real-engine")]
struct InstallFailure {
    /// For the person, until the UI has its own text for `blocked`.
    message: String,
    /// For the update log: an error number or a fixed word.
    detail: String,
    /// Set when Windows refused to run the installer while Seam was still open.
    blocked: Option<BlockCode>,
}

#[cfg(feature = "real-engine")]
impl InstallFailure {
    fn from_plugin(err: &tauri_plugin_updater::Error) -> Self {
        Self {
            message: describe_updater_error(err),
            detail: error_detail(err),
            blocked: None,
        }
    }
}

/// ERROR_ELEVATION_REQUIRED: the installer asks for administrator rights, which a plain process
/// start cannot give. Ours never does (`installMode: currentUser`); if one ever does, the
/// plugin's own start handles it.
#[cfg(all(windows, feature = "real-engine"))]
const ERROR_ELEVATION_REQUIRED: i32 = 740;

/// Whether Smart App Control enforces on this computer: 1 on, 0 off, 2 evaluation. Read only,
/// and only after Windows has refused the installer, to name the refusal correctly.
#[cfg(all(windows, feature = "real-engine"))]
fn smart_app_control_state() -> Option<u32> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let reg = PathBuf::from(std::env::var_os("SystemRoot")?)
        .join("System32")
        .join("reg.exe");
    let output = std::process::Command::new(reg)
        .args([
            "query",
            r"HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy",
            "/v",
            "VerifiedAndReputablePolicyState",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    update_attempt::parse_smart_app_control_state(&String::from_utf8_lossy(&output.stdout))
}

/// Starts Seam again after an update that could not be handed to the installer once the engine
/// was stopped, and ends this process. The marker written before makes the new process say
/// what happened.
///
/// Not `AppHandle::restart`: away from the main thread that only posts an exit request and
/// sleeps for ever, and it passes `--background` on, which would hide the window with the
/// message. `cleanup_before_exit` drops the single-instance lock (its mutex handle is closed),
/// so the new process does not take this one for a running Seam and quit.
#[cfg(feature = "real-engine")]
fn restart_after_failed_handoff(app: &AppHandle) -> ! {
    app.cleanup_before_exit();
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::process::Command::new(exe)
            .args(update_attempt::restart_args(std::env::args_os().skip(1)))
            .spawn();
    }
    // If Seam could not be started, the marker stays for the next start by hand.
    std::process::exit(1);
}

/// Installs a downloaded, signature-checked update on Windows. Returns only when the update was
/// not handed over; after the installer is let run the process exits.
///
/// The plugin's own `install()` runs our shutdown hook first, starts the installer and exits
/// without looking back. When Windows refuses the installer (Smart App Control refuses every
/// unsigned program it has no good reputation for), the engine is then already stopped, the
/// tray icon gone and the window hidden: Seam looks closed, nothing is said, and the old version
/// is what opens next.
///
/// Here the installer is created suspended first, with its real arguments. A refusal arrives
/// from that creation while Seam is whole. After a yes Seam shuts down exactly as before, lets
/// that same process run and exits at once: the installer's check for a running Seam acts
/// immediately, so Seam must not live beside it. An installer that dies later is found at the
/// next start (`notApplied`).
#[cfg(all(windows, feature = "real-engine"))]
fn install_on_windows(
    app: &AppHandle,
    update: &tauri_plugin_updater::Update,
    bytes: &[u8],
) -> Result<(), InstallFailure> {
    use update_attempt::SuspendedProcess;

    // Anything that is not a plain program file (a zipped installer, an MSI) keeps the plugin's
    // path, hook included.
    if !bytes.starts_with(b"MZ") {
        return update.install(bytes).map_err(|err| InstallFailure::from_plugin(&err));
    }

    update_attempt::remove_old_installers(&std::env::temp_dir());
    let staged = update_attempt::stage_installer(&std::env::temp_dir(), &update.version, bytes)
        .map_err(|err| InstallFailure {
            message: "Could not save the update installer. Seam was not changed and keeps working.".into(),
            detail: update_attempt::os_error_detail(&err),
            blocked: None,
        })?;

    let own_args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let parameters = update_attempt::installer_parameters(&own_args);

    // Seam is fully running here: engine, tray and window. A refusal changes nothing.
    let installer = match SuspendedProcess::create(&staged.path, &parameters) {
        Ok(installer) => installer,
        Err(err) => {
            staged.discard();
            if err.raw_os_error() == Some(ERROR_ELEVATION_REQUIRED) {
                return update.install(bytes).map_err(|err| InstallFailure::from_plugin(&err));
            }
            let code = BlockCode::from_os_error(err.raw_os_error())
                .with_smart_app_control(smart_app_control_state());
            return Err(InstallFailure {
                message: code.message().into(),
                detail: update_attempt::os_error_detail(&err),
                blocked: Some(code),
            });
        }
    };

    // Windows has accepted it. From here Seam closes for the update, as it always did: marker
    // and log first, then the engine through its normal shutdown (cursor back, keys released).
    // If any of this panics, `installer` is dropped, which ends the suspended process, and
    // `run_install` starts Seam again.
    begin_windows_handoff(app);
    save_restart_marker_for_app(app, None);
    crate::shutdown_engine(app);
    app.cleanup_before_exit();

    match installer.resume() {
        // The installer runs. It closes whatever is left of Seam, replaces the program and
        // starts it again; leave at once, as the plugin does.
        Ok(_installer) => std::process::exit(0),
        // It could not be let run and has been ended. The engine is stopped, so this process
        // cannot go on as Seam: start Seam again and let it say what happened.
        Err(err) => {
            save_restart_marker_for_app(app, Some(&update_attempt::os_error_detail(&err)));
            restart_after_failed_handoff(app)
        }
    }
}

#[cfg(all(windows, feature = "real-engine"))]
fn begin_windows_handoff(app: &AppHandle) {
    let ctrl = app.state::<UpdateController>();
    let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
    inner.handoff_started = true;
    inner.machine.installer_accepted();
}

#[cfg(feature = "real-engine")]
fn finish_install_blocked(app: &AppHandle, code: BlockCode) {
    let ctrl = app.state::<UpdateController>();
    let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
    inner.installing = false;
    inner.machine.fail_install_blocked(code);
    drop(inner);
    crate::bridge::emit_snapshot(app);
    #[cfg(windows)]
    note_visible_refusal(app);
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
    let (channel, id) = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.machine.begin_check(manual)? {
            drop(inner);
            return current_update_snapshot(app);
        }
        (inner.machine.channel(), inner.machine.check_id)
    };
    crate::bridge::emit_snapshot(app);

    tokio::time::sleep(Duration::from_millis(450)).await;

    {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.machine.check_id != id {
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
pub async fn run_install(app: &AppHandle, expected_version: &str) -> Reply<()> {
    let already_ready = {
        let ctrl = app.state::<UpdateController>();
        let mut inner = ctrl.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ready = inner.machine.state() == UpdateState::Ready;
        inner.machine.begin_install(expected_version)?;
        ready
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
pub async fn install_update(app: AppHandle, expected_version: String) -> Reply<()> {
    run_install(&app, &expected_version).await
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

/// Forgets the update that did not take (`snapshot.update.failed` becomes `null`).
#[tauri::command]
pub fn dismiss_update_failure(app: AppHandle) -> Reply<()> {
    if app.state::<UpdateController>().dismiss_failure() {
        crate::bridge::emit_snapshot(&app);
    }
    Ok(())
}

/// Opens the page with the installer of the failed update (or of the newest release) in the
/// person's browser. The address is built by `update_attempt::download_page` and nothing else.
#[tauri::command]
pub fn open_update_download_page(app: AppHandle) -> Reply<String> {
    let url = app.state::<UpdateController>().download_page();
    // The mock app starts nothing outside itself: it answers with the address only.
    #[cfg(feature = "real-engine")]
    {
        #[cfg(windows)]
        let mut command = {
            // The system's own copy by its full path, never one found by searching.
            let system = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
            let mut c = std::process::Command::new(system.join("System32").join("rundll32.exe"));
            c.args(["url.dll,FileProtocolHandler", &url]);
            c
        };
        #[cfg(target_os = "macos")]
        let mut command = {
            let mut c = std::process::Command::new("/usr/bin/open");
            c.arg(&url);
            c
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut command = {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(&url);
            c
        };
        command
            .spawn()
            .map_err(|_| format!("Could not open the browser. The page is {url}"))?;
    }
    Ok(url)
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
            consume_restart_marker(&dir, "0.8.1", ExeKind::Default),
            StartupUpdateEffect::default()
        );

        write_restart_marker(
            &dir,
            &RestartMarker {
                from_version: "0.8.0".into(),
                hidden: true,
                to_version: None,
                launch_error: None,
            },
        );
        let effect = consume_restart_marker(&dir, "0.8.1", ExeKind::Default);
        assert_eq!(
            effect,
            StartupUpdateEffect {
                start_hidden: true,
                show_updated_notice: true,
                failure: None,
            }
        );
        // Consumed once; second read returns default.
        assert_eq!(
            consume_restart_marker(&dir, "0.8.1", ExeKind::Default),
            StartupUpdateEffect::default()
        );

        // Same version does not show "Updated" notice, but preserves hidden state.
        write_restart_marker(
            &dir,
            &RestartMarker {
                from_version: "0.8.1".into(),
                hidden: true,
                to_version: None,
                launch_error: None,
            },
        );
        assert_eq!(
            consume_restart_marker(&dir, "0.8.1", ExeKind::Default),
            StartupUpdateEffect {
                start_hidden: true,
                show_updated_notice: false,
                failure: None,
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn marker_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("seam-updater-marker-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn update_log(dir: &Path) -> Vec<Vec<String>> {
        std::fs::read_to_string(dir.join(update_attempt::LOG_FILE))
            .unwrap_or_default()
            .lines()
            .skip(1)
            .map(|line| line.split('\t').map(ToString::to_string).collect())
            .collect()
    }

    #[test]
    fn an_update_that_closed_seam_and_left_the_old_version_is_reported_once() {
        let dir = marker_dir();
        // The reported fault: 0.8.6-beta.2 found beta.3, downloaded it, closed for the installer,
        // and the next start was beta.2 again with nothing said.
        write_restart_marker(
            &dir,
            &RestartMarker {
                from_version: "0.8.6-beta.2".into(),
                hidden: false,
                to_version: Some("0.8.6-beta.3".into()),
                launch_error: None,
            },
        );
        let effect = consume_restart_marker(&dir, "0.8.6-beta.2", ExeKind::Default);
        assert!(!effect.show_updated_notice);
        assert_eq!(
            effect.failure,
            Some(UpdateFailure {
                to: "0.8.6-beta.3".into(),
                reason: FailureReason::NotApplied,
                code: None,
                exe: "default".into(),
                download_url: "https://github.com/seam-app/Seam/releases/tag/v0.8.6-beta.3".into(),
            })
        );
        // The evidence for next time is in the log.
        let rows = update_log(&dir);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][1..6], ["not-applied", "0.8.6-beta.2", "0.8.6-beta.3", "0.8.6-beta.2", "default"]);

        // Once per failed attempt: the next start, an ordinary one, says nothing.
        assert_eq!(
            consume_restart_marker(&dir, "0.8.6-beta.2", ExeKind::Default),
            StartupUpdateEffect::default()
        );
        assert_eq!(update_log(&dir).len(), 1);

        // It reaches the UI and goes away when a new attempt starts.
        let base = json!({ "space": null });
        let mut m = UpdateMachine::new("0.8.6-beta.2", true).with_channel(UpdateChannel::Beta);
        assert_eq!(m.snapshot(&base).failed, None);
        m.set_failure(effect.failure.clone());
        let snap = serde_json::to_value(m.snapshot(&base)).unwrap();
        assert_eq!(
            snap["failed"],
            json!({
                "to": "0.8.6-beta.3",
                "reason": "notApplied",
                "code": null,
                "exe": "default",
                "downloadUrl": "https://github.com/seam-app/Seam/releases/tag/v0.8.6-beta.3",
            })
        );
        // Looking for the update again keeps it on the screen; installing again replaces it.
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.6-beta.3".into(), None).unwrap();
        assert!(m.snapshot(&base).failed.is_some());
        m.begin_download().unwrap();
        assert_eq!(m.snapshot(&base).failed, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refused_update_loads_only_a_valid_bounded_file() {
        const HINT: &[u8] = br#"{"version":"1.0.1","code":"policy","seen":true}"#;
        for size in [0, 1, 1024, 1025] {
            let dir = marker_dir();
            if size != 0 {
                let mut bytes = HINT.to_vec();
                bytes.resize(size, b' ');
                std::fs::write(dir.join("update-refusal.json"), bytes).unwrap();
            }
            let mut m = UpdateMachine::new("1.0.0", true);
            m.load_refusal(&dir);
            assert!(m.begin_download().is_err());
            m.finish_check_available("1.0.1".into(), None).unwrap();
            assert_eq!(m.blocked, (size == 1024).then_some(BlockCode::Policy));
            assert_eq!(m.blocked_known, size == 1024);
            if size != 1024 {
                assert_eq!(m.state(), UpdateState::Available);
            }
        }
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires Developer Mode or symbolic link privilege"]
    fn refused_update_ignores_a_link_to_a_valid_hint() {
        let dir = marker_dir();
        let target = dir.join("ordinary.json");
        let bytes = br#"{"version":"1.0.1","code":"policy","seen":true}"#;
        std::fs::write(&target, bytes).unwrap();
        std::os::windows::fs::symlink_file(&target, dir.join("update-refusal.json")).unwrap();
        let mut m = UpdateMachine::new("1.0.0", true);
        m.load_refusal(&dir);
        assert!(m.refusal.is_none());
        m.finish_check_available("1.0.1".into(), None).unwrap();
        assert_eq!(m.state(), UpdateState::Available);
        assert!(!m.blocked_known);
        assert_eq!(std::fs::read(target).unwrap(), bytes);
    }

    #[test]
    fn refused_update_stays_retryable_across_silent_checks() {
        let mut m = UpdateMachine::new("1.0.0", true);
        m.apply_mock_preset("blocked-known");
        let initial = serde_json::to_value(m.snapshot(&Value::Null)).unwrap();
        assert_eq!(initial["state"], "error");
        assert_eq!(initial["available"], "1.0.1");
        assert_eq!(initial["blocked"], "smartAppControl");
        assert_eq!(initial["blockedKnown"], true);
        assert_eq!(m.begin_check(false), Ok(true));
        assert_eq!(serde_json::to_value(m.snapshot(&Value::Null)).unwrap(), initial);
        m.finish_check_error(false, "offline".into());
        assert_eq!(serde_json::to_value(m.snapshot(&Value::Null)).unwrap(), initial);
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("1.0.1".into(), None).unwrap();
        assert_eq!(serde_json::to_value(m.snapshot(&Value::Null)).unwrap(), initial);
        m.begin_download().unwrap();
        assert_eq!(m.available(), Some("1.0.1"));
        assert_eq!(m.state(), UpdateState::Downloading);
    }

    #[test]
    fn refused_update_hidden_during_a_recheck_stays_fresh() {
        let mut m = UpdateMachine::new("1.0.0", true);
        m.finish_check_available("1.0.1".into(), None).unwrap();
        m.begin_download().unwrap();
        m.fail_install_blocked(BlockCode::Policy);
        assert_eq!(m.begin_check(false), Ok(true));
        m.finish_check_available("1.0.1".into(), None).unwrap();
        let snap = serde_json::to_value(m.snapshot(&Value::Null)).unwrap();
        assert_eq!(snap["state"], "error");
        assert_eq!(snap["blocked"], "policy");
        assert_eq!(snap["blockedKnown"], false);
    }

    #[test]
    fn refused_update_is_quiet_only_after_a_visible_window_and_another_check() {
        for initially_visible in [false, true] {
            let dir = marker_dir();
            let mut m = UpdateMachine::new("1.0.0", true);
            m.load_refusal(&dir);
            m.finish_check_available("1.0.1".into(), None).unwrap();
            m.begin_download().unwrap();
            m.fail_install_blocked(BlockCode::AppControl);
            m.note_visibility(initially_visible);
            assert!(!m.snapshot(&Value::Null).blocked_known);

            // A restart can restore a hint, never an offer or permission to download.
            let mut restarted = UpdateMachine::new("1.0.0", true);
            restarted.load_refusal(&dir);
            assert!(restarted.begin_download().is_err());
            let mut pending = None;
            let describe = |v: &&str| (v.to_string(), None);
            for visible_before_check in [initially_visible, true] {
                assert_eq!(restarted.begin_check(false), Ok(true));
                restarted
                    .complete_check(restarted.check_id, false, &mut pending, Ok(Some("1.0.1")), false, describe)
                    .unwrap();
                let snap = restarted.snapshot(&Value::Null);
                assert_eq!(snap.state, UpdateState::Error);
                assert_eq!(snap.available.as_deref(), pending);
                assert_eq!(pending, Some("1.0.1"));
                assert_eq!(snap.blocked, Some(BlockCode::AppControl));
                assert_eq!(snap.blocked_known, visible_before_check);
                assert_eq!(snap.message.as_deref(), Some(BlockCode::AppControl.message()));
                // Showing from the tray alone suffices, with no focus event.
                restarted.note_visibility(true);
                assert_eq!(restarted.snapshot(&Value::Null), snap);
            }
            assert_eq!(restarted.begin_check(false), Ok(true));
            restarted
                .complete_check(restarted.check_id, false, &mut pending, Err("offline".into()), false, describe)
                .unwrap();
            assert_eq!(pending, Some("1.0.1"));
            assert!(restarted.snapshot(&Value::Null).blocked_known);
            restarted.begin_download().unwrap();
            restarted.fail_install_blocked(BlockCode::AppControl);
            assert!(!restarted.snapshot(&Value::Null).blocked_known);
            restarted.begin_download().unwrap();
            restarted.installer_accepted();
            let mut old = UpdateMachine::new("1.0.0", true);
            old.load_refusal(&dir);
            old.finish_check_available("1.0.1".into(), None).unwrap();
            assert_eq!(old.state(), UpdateState::Available);
        }
    }

    #[test]
    fn refused_update_background_check_offers_a_newer_version_and_forgets_the_old_one() {
        let dir = marker_dir();
        let mut m = UpdateMachine::new("1.0.0", true);
        m.load_refusal(&dir);
        m.apply_mock_preset("blocked-known");
        assert_eq!(m.begin_check(false), Ok(true));
        m.finish_check_available("1.0.2".into(), None).unwrap();
        let snap = m.snapshot(&Value::Null);
        assert_eq!(snap.state, UpdateState::Available);
        assert_eq!(snap.available.as_deref(), Some("1.0.2"));
        assert!(!snap.blocked_known && snap.blocked.is_none() && snap.message.is_none());
        let mut restarted = UpdateMachine::new("1.0.0", true);
        restarted.load_refusal(&dir);
        assert!(restarted.refusal.is_none());
    }

    #[test]
    fn refused_update_retry_cannot_start_a_version_found_before_the_command_arrives() {
        let mut m = UpdateMachine::new("1.0.0", true);
        m.apply_mock_preset("blocked-known");
        let clicked = m.available().unwrap().to_owned();
        let mut pending = Some("1.0.1");
        assert_eq!(m.begin_check(false), Ok(true));
        m.complete_check(m.check_id, false, &mut pending, Ok(Some("1.0.2")), false, |v| {
            (v.to_string(), None)
        }).unwrap();
        assert_eq!(pending, Some("1.0.2"));
        assert!(m.begin_install(&clicked).is_err(), "the button offered {clicked}");
        assert_eq!(m.state(), UpdateState::Available);
        assert_eq!(m.available(), pending);
        m.begin_install("1.0.2").unwrap();
        assert_eq!(m.state(), UpdateState::Downloading);
    }

    #[test]
    fn refused_update_partial_beta_outage_keeps_the_retry_until_a_newer_offer() {
        let mut m = UpdateMachine::new("1.0.0", true).with_channel(UpdateChannel::Beta);
        let beta = "1.1.0-beta.2";
        m.finish_check_available(beta.into(), None).unwrap();
        m.fail_install_blocked(BlockCode::Policy);
        m.note_visibility(true);
        let mut pending = Some(beta);
        let describe = |v: &&str| (v.to_string(), None);
        // The beta manifest failed. Stable answered with no update or an older version.
        for offer in [Some(beta), None, Some("1.0.1")] {
            assert_eq!(m.begin_check(false), Ok(true));
            m.complete_check(m.check_id, false, &mut pending, Ok(offer), true, describe).unwrap();
            assert_eq!(pending, Some(beta));
            assert_eq!(m.available(), pending);
            let snap = m.snapshot(&Value::Null);
            assert_eq!(snap.blocked, Some(BlockCode::Policy));
            assert!(snap.blocked_known);
            let mut retry = m.clone();
            retry.begin_install(beta).unwrap();
            assert_eq!(retry.state(), UpdateState::Downloading);
        }
        // Both manifests answering with no update really does withdraw the offer.
        let mut withdrawn = m.clone();
        let mut old = pending;
        assert_eq!(withdrawn.begin_check(false), Ok(true));
        withdrawn.complete_check(withdrawn.check_id, false, &mut old, Ok(None), false, describe).unwrap();
        assert_eq!(old, None);
        assert!(withdrawn.begin_install(beta).is_err());

        assert_eq!(m.begin_check(false), Ok(true));
        m.complete_check(m.check_id, false, &mut pending, Ok(Some("1.1.0")), true, describe).unwrap();
        assert_eq!(pending, Some("1.1.0"));
        assert_eq!(m.state(), UpdateState::Available);
        assert!(m.refusal.is_none());
    }

    #[test]
    fn refused_update_late_check_cannot_replace_an_explicit_retry() {
        let mut m = UpdateMachine::new("1.0.0", true);
        m.apply_mock_preset("blocked-known");
        let mut pending = Some("1.0.1");
        assert_eq!(m.begin_check(false), Ok(true));
        let id = m.check_id;
        m.begin_download().unwrap();
        m.complete_check(id, false, &mut pending, Ok(Some("1.0.2")), false, |v| (v.to_string(), None)).unwrap();
        assert_eq!(m.state(), UpdateState::Downloading);
        assert_eq!(pending, Some("1.0.1"));
        assert_eq!(m.available(), pending);
    }

    #[test]
    fn refused_update_only_remembers_application_control_and_policy() {
        use BlockCode::*;
        for code in [SmartAppControl, AppControl, Policy, Antivirus, AccessDenied, Other] {
            let mut m = UpdateMachine::new("1.0.0", true);
            m.finish_check_available("1.0.1".into(), None).unwrap();
            m.fail_install_blocked(code);
            m.note_visibility(true);
            m.finish_check_available("1.0.1".into(), None).unwrap();
            let snap = m.snapshot(&Value::Null);
            let known = matches!(code, SmartAppControl | AppControl | Policy);
            assert_eq!(snap.blocked, known.then_some(code));
            assert_eq!(snap.blocked_known, known);
            if known {
                let text = snap.message.unwrap();
                assert!(!text.contains("will not help"));
                assert!(if code == SmartAppControl {
                    text.contains("Windows could not confirm") && text.ends_with("It may allow it later.")
                } else {
                    text.contains("The update can be installed only if that policy allows it.")
                });
            }
        }
    }

    #[test]
    fn an_installer_windows_refuses_leaves_seam_open_with_its_own_reason() {
        let base = json!({ "space": null });
        let mut m = UpdateMachine::new("0.8.6-beta.2", true).with_channel(UpdateChannel::Beta);
        assert_eq!(m.begin_check(true), Ok(true));
        m.finish_check_available("0.8.6-beta.3".into(), None).unwrap();
        m.begin_download().unwrap();
        m.record_download_progress(10, Some(10));
        m.mark_ready();

        // Smart App Control answers the start of the unsigned installer with error 4551.
        let code = BlockCode::from_os_error(Some(4551)).with_smart_app_control(Some(1));
        m.fail_install_blocked(code);
        let snap = serde_json::to_value(m.snapshot(&base)).unwrap();
        assert_eq!(snap["state"], "error");
        assert_eq!(snap["blocked"], "smartAppControl");
        // The update is still on offer and nothing claims that Seam closed for it.
        assert_eq!(snap["available"], "0.8.6-beta.3");
        assert_eq!(snap["failed"], json!(null));
        assert!(snap["message"].as_str().unwrap().contains("Smart App Control"));

        // Any other install error has no such code, and a new attempt clears it.
        m.fail_install("Download failed".into());
        assert_eq!(m.snapshot(&base).blocked, None);
        m.fail_install_blocked(code);
        m.begin_download().unwrap();
        assert_eq!(m.snapshot(&base).blocked, None);
        // A check that finds nothing newer leaves no stale code behind either.
        m.fail_install_blocked(code);
        m.finish_check_up_to_date();
        assert_eq!(m.snapshot(&base).blocked, None);
    }

    #[test]
    fn an_installer_that_could_not_be_started_comes_back_visible_with_its_reason() {
        let dir = marker_dir();
        write_restart_marker(
            &dir,
            &RestartMarker {
                from_version: "0.8.6".into(),
                hidden: false,
                to_version: Some("0.8.7".into()),
                launch_error: Some("os-error-5".into()),
            },
        );
        let effect = consume_restart_marker(&dir, "0.8.6", ExeKind::Custom);
        assert!(!effect.start_hidden);
        assert!(!effect.show_updated_notice);
        let failure = effect.failure.expect("the failed launch");
        assert_eq!(failure.reason, FailureReason::LaunchFailed);
        assert_eq!(failure.code, Some(BlockCode::AccessDenied));
        assert_eq!(failure.to, "0.8.7");
        assert_eq!(failure.exe, "custom");
        assert_eq!(failure.download_url, "https://github.com/seam-app/Seam/releases/latest");
        // Its log row was written when it happened; the start adds none.
        assert!(update_log(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_false_alarm_after_a_good_update_an_old_marker_or_a_version_put_back_by_hand() {
        let dir = marker_dir();
        let marker = |from: &str, to: Option<&str>| RestartMarker {
            from_version: from.into(),
            hidden: true,
            to_version: to.map(Into::into),
            launch_error: None,
        };
        let quiet_but_hidden = StartupUpdateEffect {
            start_hidden: true,
            show_updated_notice: false,
            failure: None,
        };

        // An update that worked: the "Updated" notice, no failure, and a log row.
        write_restart_marker(&dir, &marker("0.8.6-beta.2", Some("0.8.6-beta.3")));
        assert_eq!(
            consume_restart_marker(&dir, "0.8.6-beta.3", ExeKind::Default),
            StartupUpdateEffect { show_updated_notice: true, ..quiet_but_hidden.clone() }
        );
        assert_eq!(update_log(&dir).last().unwrap()[1], "applied");

        // A marker as 0.8.6-beta.3 and older write it, read by this version: no target, so it
        // cannot be called a failure. Exactly the bytes the old code wrote.
        std::fs::write(
            dir.join(UPDATE_RESTART_MARKER_FILE),
            br#"{"fromVersion":"0.8.6-beta.3","hidden":true}"#,
        )
        .unwrap();
        assert_eq!(
            consume_restart_marker(&dir, "0.8.6-beta.3", ExeKind::Default),
            quiet_but_hidden
        );
        // And the old code reads a new marker: unknown fields are ignored by it as well.
        let new = serde_json::to_value(marker("0.8.6", Some("0.8.7"))).unwrap();
        assert_eq!(new, json!({ "fromVersion": "0.8.6", "hidden": true, "toVersion": "0.8.7" }));

        // An older version installed by hand after a failed attempt: neither notice nor alarm.
        write_restart_marker(&dir, &marker("0.8.6-beta.2", Some("0.8.6-beta.3")));
        assert_eq!(consume_restart_marker(&dir, "0.8.5", ExeKind::Default), quiet_but_hidden);

        // A damaged marker says nothing and is removed.
        std::fs::write(dir.join(UPDATE_RESTART_MARKER_FILE), b"{ not json").unwrap();
        assert_eq!(
            consume_restart_marker(&dir, "0.8.6", ExeKind::Default),
            StartupUpdateEffect::default()
        );
        assert!(!dir.join(UPDATE_RESTART_MARKER_FILE).exists());

        // An ordinary start and a start after a crash: no marker, nothing said, nothing logged.
        let rows = update_log(&dir).len();
        assert_eq!(
            consume_restart_marker(&dir, "0.8.6", ExeKind::Default),
            StartupUpdateEffect::default()
        );
        assert_eq!(update_log(&dir).len(), rows);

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
            ("failed", UpdateState::Idle),
            ("launch-failed", UpdateState::Idle),
            ("blocked", UpdateState::Error),
            ("blocked-policy", UpdateState::Error),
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
            if preset == "failed" || preset == "launch-failed" {
                let failed = snap.failed.as_ref().expect("the failed update");
                let reason = if preset == "failed" {
                    FailureReason::NotApplied
                } else {
                    FailureReason::LaunchFailed
                };
                assert_eq!(failed.reason, reason);
                assert!(is_update_for_channel(UpdateChannel::Stable, &snap.current, &failed.to).unwrap());
            }
            if preset == "blocked" {
                assert_eq!(snap.blocked, Some(BlockCode::SmartAppControl));
                assert!(snap.available.is_some() && snap.message.is_some());
            }
            if preset == "unconfigured" {
                assert!(!snap.configured);
                assert_eq!(snap.blocked, None, "the code belongs to the error state only");
            }
        }
    }
}
