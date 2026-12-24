use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result};
use seam_clipboard::DEFAULT_CLIPBOARD_MAX_FILE_MB;
use seam_core::feel::Feel;
use seam_core::hotkeys::Hotkeys;
use seam_net::{set_dir_restricted, write_file_restricted, DEFAULT_PORT};
use seam_proto::{DisplayInfo, HostId, Layout, ModifierLayout, Os, Platform, SpaceOptions, SpaceState};
use serde::{Deserialize, Deserializer, Serialize};
use uuid::Uuid;
use zeroize::Zeroize;

use crate::types::EngineNotice;

static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Default corner dead-zone in logical units.
pub const DEFAULT_CORNER_DEADZONE: u32 = 4;

/// Default emergency release hotkey label (display-only in v1/v2; enforced in `seam-core`).
pub const DEFAULT_EMERGENCY_HOTKEY: &str = "Ctrl+Alt+Shift+Esc";

/// Exclusive upper ceiling for replicated `Layout` / `SpaceOptions` versions and profile `last_used`.
pub const MAX_WIRE_VERSION: u64 = u64::MAX / 2;

/// Return the OS-appropriate Seam configuration directory:
/// - Windows: `%APPDATA%\Seam`
/// - macOS: `~/Library/Application Support/Seam`
pub fn default_config_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Seam")
}

/// What this build runs on.
pub const fn current_platform() -> Platform {
    #[cfg(target_os = "macos")]
    {
        Platform::MacOs
    }
    #[cfg(target_os = "linux")]
    {
        Platform::Linux
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Platform::Windows
    }
}

/// What this build says it runs on in protocol-8 messages: a Linux computer says `Windows`
/// (see [`seam_proto::Os`]).
pub const fn current_os() -> Os {
    current_platform().wire_os()
}

/// Best-effort local computer hostname for initial config creation.
pub fn default_host_name() -> String {
    hostname::get()
        .ok()
        .and_then(|os| os.into_string().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Seam Host".to_string())
}

fn default_corner_deadzone() -> u32 {
    DEFAULT_CORNER_DEADZONE
}

fn default_hotkey() -> String {
    DEFAULT_EMERGENCY_HOTKEY.to_string()
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

fn default_clipboard_max_file_mb() -> u32 {
    DEFAULT_CLIPBOARD_MAX_FILE_MB
}

fn default_true() -> bool {
    true
}

/// Which releases this computer is offered by the in-app updater.
///
/// Local to this computer: it is saved in `config.json` and shown to the UI, and is never sent to
/// other computers. Anything that is not exactly `"beta"` reads as [`UpdateChannel::Stable`], so a
/// missing, misspelt or future value can never opt a computer into test versions or make
/// `config.json` unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChannel {
    /// Released versions only.
    #[default]
    Stable,
    /// Released versions and pre-releases (`X.Y.Z-beta.N`).
    Beta,
}

impl<'de> Deserialize<'de> for UpdateChannel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = serde_json::Value::deserialize(deserializer)?;
        Ok(match raw.as_str() {
            Some("beta") => Self::Beta,
            _ => Self::Stable,
        })
    }
}

/// Reads `true` only from the JSON value `true`. Anything else, a string, a number or a value a
/// later version writes, is `false` and never an error: an experimental switch must not be turned
/// on by a damaged file, and must not make `config.json` unreadable.
fn only_true<'de, D: Deserializer<'de>>(deserializer: D) -> std::result::Result<bool, D::Error> {
    Ok(serde_json::Value::deserialize(deserializer)?.as_bool().unwrap_or(false))
}

fn migrate_modifier_layout(
    modifier_layout: Option<ModifierLayout>,
    legacy_swap_cmd_ctrl: Option<bool>,
) -> ModifierLayout {
    match modifier_layout {
        Some(layout) => layout,
        None => match legacy_swap_cmd_ctrl {
            Some(true) => ModifierLayout::Positional,
            Some(false) => ModifierLayout::None,
            None => ModifierLayout::Positional,
        },
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OptionsSerde {
    #[serde(default, alias = "combine_devices")]
    combine_devices: Option<bool>,
    #[serde(default, alias = "modifier_layout")]
    modifier_layout: Option<ModifierLayout>,
    /// Legacy v0.1 option migrated on load (`true` -> `Positional`, `false` -> `None`).
    #[serde(default, alias = "swap_cmd_ctrl")]
    swap_cmd_ctrl: Option<bool>,
    #[serde(default = "default_corner_deadzone", alias = "corner_deadzone")]
    corner_deadzone: u32,
    #[serde(default = "default_hotkey")]
    hotkey: String,
    #[serde(default, alias = "clipboard_sync")]
    clipboard_sync: bool,
    #[serde(
        default = "default_clipboard_max_file_mb",
        alias = "clipboard_max_file_mb"
    )]
    clipboard_max_file_mb: u32,
    #[serde(default, alias = "start_at_login")]
    start_at_login: bool,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "default_true", alias = "audio_send_enabled")]
    audio_send_enabled: bool,
    #[serde(default, alias = "update_channel")]
    update_channel: UpdateChannel,
    #[serde(default = "default_true", alias = "connection_tips")]
    connection_tips: bool,
    #[serde(default)]
    hotkeys: Hotkeys,
    #[serde(default, alias = "shortcut_translation")]
    shortcut_translation: bool,
    #[serde(default, alias = "clipboard_history")]
    clipboard_history: bool,
    #[serde(default, alias = "focus_cue")]
    focus_cue: bool,
    #[serde(default)]
    feel: Feel,
    #[serde(default, alias = "file_drag", deserialize_with = "only_true")]
    file_drag: bool,
}

/// User-configurable daemon options persisted in `config.json` and exposed in `Snapshot`.
///
/// Serializes as camelCase JSON for the UI and accepts camelCase, snake_case, and legacy v0.1
/// `swapCmdCtrl` (migrated to `modifierLayout`: `true` → `Positional`, `false` → `None`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", from = "OptionsSerde")]
pub struct Options {
    /// When `true` (default), keyboards and mice on all computers in the Space drive the single
    /// active cursor. When `false`, local input on a non-focus computer takes focus back.
    pub combine_devices: bool,
    /// Cross-OS modifier key remapping policy (`"positional"` | `"ctrlCmdSwap"` | `"none"`).
    pub modifier_layout: ModifierLayout,
    /// Dead-zone distance in logical units from monitor corners that blocks crossing (default `4`).
    pub corner_deadzone: u32,
    /// Emergency release hotkey label (fixed `Ctrl+Alt+Shift+Esc` in v1/v2).
    pub hotkey: String,
    /// Synchronize clipboard across hosts on focus handoff (default `false`).
    pub clipboard_sync: bool,
    /// Maximum total size in MiB for clipboard file transfers (default `2048`).
    pub clipboard_max_file_mb: u32,
    /// Launch Seam automatically on user login (default `false`; managed by the app shell).
    pub start_at_login: bool,
    /// TCP & UDP listening port for Seam peer connections (default `24800`).
    pub port: u16,
    /// Whether this computer captures and streams its system audio when another host is the
    /// Space audio output host (default `true`).
    pub audio_send_enabled: bool,
    /// Update channel of this computer (default `stable`). Read by the app shell's updater; the
    /// engine only stores it.
    pub update_channel: UpdateChannel,
    /// Whether a computer's connection popover explains a cause Seam recognised and what helps
    /// (today: AWDL sessions of a Mac). Default `true`; "Don't show again" turns it off. Local
    /// to this computer, never sent to others.
    pub connection_tips: bool,
    /// This keyboard's hotkeys for going to a computer and for "Stay here". Local to this
    /// computer. Changed through `Engine::set_hotkey`, which checks them.
    pub hotkeys: Hotkeys,
    /// Whether keys that arrive from a computer of the other kind (a Mac's keyboard on a PC, a
    /// PC's keyboard on a Mac) are translated so that shortcuts mean the same thing. Default
    /// `false`. Local to this computer and applied here, where the keys are injected; never
    /// sent to others. While it is on, the Space's `modifier_layout` does not apply to keys
    /// that arrive here.
    pub shortcut_translation: bool,
    /// Whether this computer keeps a list of what its clipboard held lately, in memory only.
    /// Default `false`; turning it off forgets the list. Local to this computer, never sent to
    /// others.
    pub clipboard_history: bool,
    /// Whether this computer shows on its screen where the cursor arrived, and why one of its
    /// hotkeys did nothing. Default `false`. Local to this computer, never sent to others.
    pub focus_cue: bool,
    /// Pointer speed, scroll speed and scroll direction for input that arrives from another
    /// computer. The default changes nothing. Local to this computer and applied here, where
    /// the input is injected; never sent to others and never applied to this computer's own
    /// devices.
    pub feel: Feel,
    /// Experimental, not in the interface yet: whether files can be dragged between this computer
    /// and others. Default `false`, and then this computer sends and accepts nothing of it. Local
    /// to this computer; the others learn it from an announcement while it is on.
    pub file_drag: bool,
}

impl From<OptionsSerde> for Options {
    fn from(raw: OptionsSerde) -> Self {
        Self {
            combine_devices: raw.combine_devices.unwrap_or(true),
            modifier_layout: migrate_modifier_layout(raw.modifier_layout, raw.swap_cmd_ctrl),
            corner_deadzone: raw.corner_deadzone,
            hotkey: raw.hotkey,
            clipboard_sync: raw.clipboard_sync,
            clipboard_max_file_mb: raw.clipboard_max_file_mb,
            start_at_login: raw.start_at_login,
            port: raw.port,
            audio_send_enabled: raw.audio_send_enabled,
            update_channel: raw.update_channel,
            connection_tips: raw.connection_tips,
            hotkeys: raw.hotkeys.tidy(),
            shortcut_translation: raw.shortcut_translation,
            clipboard_history: raw.clipboard_history,
            focus_cue: raw.focus_cue,
            feel: raw.feel,
            file_drag: raw.file_drag,
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            combine_devices: true,
            modifier_layout: ModifierLayout::Positional,
            corner_deadzone: DEFAULT_CORNER_DEADZONE,
            hotkey: DEFAULT_EMERGENCY_HOTKEY.to_string(),
            clipboard_sync: true,
            clipboard_max_file_mb: DEFAULT_CLIPBOARD_MAX_FILE_MB,
            start_at_login: false,
            port: DEFAULT_PORT,
            audio_send_enabled: true,
            update_channel: UpdateChannel::Stable,
            connection_tips: true,
            hotkeys: Hotkeys::default(),
            shortcut_translation: false,
            clipboard_history: false,
            focus_cue: false,
            feel: Feel::default(),
            file_drag: false,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpaceOptionsSerde {
    version: u64,
    #[serde(default, alias = "updated_by")]
    updated_by: HostId,
    #[serde(default, alias = "combine_devices")]
    combine_devices: Option<bool>,
    #[serde(default, alias = "modifier_layout")]
    modifier_layout: Option<ModifierLayout>,
    #[serde(default, alias = "swap_cmd_ctrl")]
    swap_cmd_ctrl: Option<bool>,
    #[serde(default, alias = "audio_output_host")]
    audio_output_host: Option<HostId>,
}

fn deserialize_space_options_migrated<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<SpaceOptions>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: Option<SpaceOptionsSerde> = Option::deserialize(deserializer)?;
    Ok(raw.map(|r| {
        SpaceOptions::new(
            r.version,
            r.updated_by,
            r.combine_devices.unwrap_or(true),
            migrate_modifier_layout(r.modifier_layout, r.swap_cmd_ctrl),
        )
        .with_audio_output_host(r.audio_output_host)
    }))
}

/// Persisted Space membership and v0.2 cryptographic state.
///
/// Legacy v0.1 / v0.2-alpha configs only contain `code` and `name` (`space_state: None`); on
/// startup they are migrated by clearing the Space and setting `EngineNotice::SpaceReset`.
/// Plaintext passwords are NEVER persisted to disk — only the Argon2id-derived `join_psk_hex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceConfig {
    pub code: String,
    pub name: String,
    /// Authoritative owner-signed Space membership and security state (`None` on legacy v0.1 configs).
    #[serde(default, alias = "space_state")]
    pub space_state: Option<SpaceState>,
    /// 32-byte Space member PSK (64 hex chars) for Mode-Member Noise `XXpsk3` connections.
    #[serde(default, alias = "member_psk_hex")]
    pub member_psk_hex: Option<String>,
    /// 32-byte Argon2id join PSK (64 hex chars) for Mode-Join Noise `XXpsk3` connections.
    #[serde(default, alias = "join_psk_hex")]
    pub join_psk_hex: Option<String>,
    /// Whether joining this Space currently requires a password.
    #[serde(default, alias = "has_password")]
    pub has_password: bool,
    /// The join code was made by 0.8.5 or newer, so it was never announced with the old tag
    /// that let a listener work the code out (SEAM-08-22). Absent in older files: `false`.
    #[serde(default)]
    pub code_unexposed: bool,
}

impl SpaceConfig {
    /// Returns `true` if this config represents a legacy v0.1 / v0.2-alpha owner-less Space that
    /// must be reset and re-created under v0.2 security.
    pub fn is_legacy_v1(&self) -> bool {
        self.space_state.is_none() || self.member_psk_hex.is_none()
    }
}

/// Persisted metadata for a previously seen Space peer (so offline peers stay visible on canvas).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KnownPeer {
    pub id: HostId,
    pub name: String,
    /// As the peer's messages say it, so that older versions of Seam can read this file.
    pub os: Os,
    /// What the peer announced beyond that (a Linux computer). Absent for Windows and macOS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    #[serde(default)]
    pub displays: Vec<DisplayInfo>,
}

/// Persistent daemon configuration stored as `<config_dir>/config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    #[serde(alias = "host_id")]
    pub host_id: HostId,
    #[serde(alias = "host_name")]
    pub host_name: String,
    #[serde(default)]
    pub space: Option<SpaceConfig>,
    #[serde(default)]
    pub layout: Option<Layout>,
    /// Saved arrangements for this Space, most recently used first.
    #[serde(default)]
    pub layout_profiles: Option<Vec<seam_proto::LayoutProfile>>,
    /// A pre-profile arrangement whose displays were absent at upgrade. Bind their scale
    /// from the first matching inventory before importing it into the normal profile cache.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_v3_layout: Option<Layout>,
    /// Replicated versioned Space-wide options (synced alongside `layout`).
    #[serde(
        default,
        alias = "space_options",
        deserialize_with = "deserialize_space_options_migrated"
    )]
    pub space_options: Option<SpaceOptions>,
    #[serde(default, alias = "known_peers")]
    pub known_peers: Vec<KnownPeer>,
    #[serde(default)]
    pub options: Options,
    /// One-time user-facing notice (`"removed"` or `"spaceReset"`), cleared by `dismiss_notice()`.
    #[serde(default, alias = "pending_notice")]
    pub pending_notice: Option<EngineNotice>,
    /// Local-only authority for whether this computer's OS display arrangement is locked (`true` by
    /// default). Remote `Message::Layout.host_locks` can never override this setting.
    #[serde(default = "default_true", alias = "local_lock_arrangement")]
    pub local_lock_arrangement: bool,
    /// Owner-only list of removed members' X25519 static public keys (64-char lowercase hex)
    /// refused on join even if joining is reopened, until explicitly re-admitted by the owner.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        alias = "revoked_static_pubs"
    )]
    pub revoked_static_pubs: Vec<String>,
    /// True when joining was automatically closed because the owner removed a member.
    #[serde(default, alias = "joins_closed_by_removal")]
    pub joins_closed_by_removal: bool,
    /// Owner only: a computer was removed and no new join code could be made, because the
    /// Space password is not stored here. Joining cannot be reopened with the old code.
    #[serde(default)]
    pub new_code_required: bool,
    /// Owner only: the "a new join code is recommended" notice was dismissed.
    #[serde(default)]
    pub code_advice_dismissed: bool,
}

/// `config.json` exists but is not valid. Returned by [`Config::load_or_create`], which never
/// deletes or rewrites such a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigDamaged {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

impl ConfigDamaged {
    /// Text for the error dialog the app shows before it exits.
    pub fn user_message(&self) -> String {
        format!(
            "Seam can't start because its settings file is damaged.\n\n{}\n\n\
             Seam has not changed this file. Rename or delete it and start Seam again: \
             Seam will create new settings, and this computer will have to join its Space again.\n\n\
             The problem is at line {}, column {}.",
            self.path.display(),
            self.line,
            self.column
        )
    }
}

impl std::fmt::Display for ConfigDamaged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "failed to parse config {} (line {}, column {})",
            self.path.display(),
            self.line,
            self.column
        )
    }
}

impl std::error::Error for ConfigDamaged {}

impl Config {
    /// Path to `config.json` inside `config_dir`.
    pub fn file_path(config_dir: &Path) -> PathBuf {
        config_dir.join("config.json")
    }

    /// Load `<config_dir>/config.json` if it exists, or initialize and persist a fresh default config.
    pub fn load_or_create(
        config_dir: &Path,
        override_host_id: Option<HostId>,
        override_host_name: Option<String>,
    ) -> Result<Self> {
        let path = Self::file_path(config_dir);
        if path.exists() {
            let mut raw = fs::read_to_string(&path)
                .with_context(|| format!("failed to read config {}", path.display()))?;
            // The file is left exactly as it is: it may still hold the Space, and only the user
            // can decide to discard it. The parser's own message can quote values from the
            // file, so only the position is kept.
            let parse_res: Result<Self> = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
                .map_err(|e| {
                    anyhow::Error::new(ConfigDamaged {
                        path: path.clone(),
                        line: e.line(),
                        column: e.column(),
                    })
                });
            // Configs written before 0.8 kept this computer's arrangement lock only inside the
            // shared layout. Carry that choice over once instead of silently re-locking.
            let has_local_lock =
                raw.contains("\"localLockArrangement\"") || raw.contains("\"local_lock_arrangement\"");
            raw.zeroize();
            return parse_res.map(|mut cfg| {
                if !has_local_lock {
                    if let Some(layout) = &cfg.layout {
                        cfg.local_lock_arrangement = layout.is_host_locked(cfg.host_id);
                    }
                }
                cfg.sanitize_counters();
                cfg
            });
        }

        let cfg = Self {
            host_id: override_host_id.unwrap_or_else(Uuid::new_v4),
            host_name: override_host_name.unwrap_or_else(default_host_name),
            space: None,
            layout: None,
            layout_profiles: Some(Vec::new()),
            pending_v3_layout: None,
            space_options: None,
            known_peers: Vec::new(),
            options: Options::default(),
            pending_notice: None,
            local_lock_arrangement: true,
            revoked_static_pubs: Vec::new(),
            joins_closed_by_removal: false,
            new_code_required: false,
            code_advice_dismissed: false,
        };
        cfg.save(config_dir)?;
        Ok(cfg)
    }

    /// Reset any persisted out-of-range Lamport versions (e.g. `>= MAX_WIRE_VERSION`) so a
    /// poisoned `config.json` can never brick subsequent local edits across restarts.
    pub fn sanitize_counters(&mut self) {
        if let Some(layout) = self.layout.as_mut() {
            if layout.version >= MAX_WIRE_VERSION {
                layout.version = 0;
            }
        }
        if let Some(pending) = self.pending_v3_layout.as_mut() {
            if pending.version >= MAX_WIRE_VERSION {
                pending.version = 0;
            }
        }
        if let Some(opts) = self.space_options.as_mut() {
            if opts.version >= MAX_WIRE_VERSION {
                opts.version = 0;
            }
        }
        if let Some(profiles) = self.layout_profiles.as_mut() {
            profiles.retain(|p| {
                p.layout.version > 0
                    && p.layout.version < MAX_WIRE_VERSION
                    && p.last_used >= p.layout.version
                    && p.last_used < MAX_WIRE_VERSION
            });
        }
    }

    /// Atomically persist the config JSON into `<config_dir>/config.json` with restrictive
    /// permissions (`0600` on Unix) because it contains Space join/member PSKs.
    pub fn save(&self, config_dir: &Path) -> Result<()> {
        fs::create_dir_all(config_dir)
            .with_context(|| format!("failed to create config dir {}", config_dir.display()))?;
        set_dir_restricted(config_dir)
            .with_context(|| format!("failed to set permissions on {}", config_dir.display()))?;
        let path = Self::file_path(config_dir);
        let seq = SAVE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = config_dir.join(format!("config.json.tmp.{}.{seq}", std::process::id()));
        let mut json =
            serde_json::to_string_pretty(self).context("failed to serialize config JSON")?;
        let write_res = write_file_restricted(&tmp, json.as_bytes())
            .with_context(|| format!("failed to write temp config {}", tmp.display()));
        json.zeroize();
        write_res?;
        fs::rename(&tmp, &path)
            .with_context(|| format!("failed to replace config {}", path.display()))?;
        Ok(())
    }
}

/// Encode a 32-byte static public key as 64 lowercase hex characters.
pub fn encode_static_pub_hex(key: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in key {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a 64-character hex string into a 32-byte static public key.
pub fn decode_static_pub_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = (nibble(bytes[2 * i])? << 4) | nibble(bytes[2 * i + 1])?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pre_0_8_config_keeps_an_unlocked_arrangement() {
        let dir = std::env::temp_dir().join(format!("seam-config-lock-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut cfg = Config::load_or_create(&dir, None, Some("test".into())).unwrap();
        let mut layout = Layout::new(1, cfg.host_id, Vec::new());
        layout.set_host_locked(cfg.host_id, false);
        cfg.layout = Some(layout);
        cfg.save(&dir).unwrap();

        // A 0.8 config has the key and it wins over the layout.
        let reloaded = Config::load_or_create(&dir, None, None).unwrap();
        assert!(reloaded.local_lock_arrangement);

        // A 0.7 config has no such key: the layout's lock for this computer is carried over.
        let path = Config::file_path(&dir);
        let mut json: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("localLockArrangement").unwrap();
        fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();
        let migrated = Config::load_or_create(&dir, None, None).unwrap();
        assert!(!migrated.local_lock_arrangement);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn connection_tips_are_on_until_turned_off_and_stay_off_after_a_save() {
        // A config written before the option existed, and the default.
        let old: Options = serde_json::from_str("{}").unwrap();
        assert!(old.connection_tips);
        assert!(Options::default().connection_tips);
        // "Don't show again" in the UI writes `connectionTips: false`.
        let off: Options = serde_json::from_str(r#"{"connectionTips":false}"#).unwrap();
        assert!(!off.connection_tips);
        assert_eq!(serde_json::to_value(&off).unwrap()["connectionTips"], false);
        let reloaded: Options = serde_json::from_value(serde_json::to_value(&off).unwrap()).unwrap();
        assert!(!reloaded.connection_tips);
    }

    #[test]
    fn file_drag_is_off_unless_the_file_says_true_and_survives_a_save() {
        // A config written by 0.8.5 or a beta has no such key.
        let old: Options = serde_json::from_str(r#"{"clipboardSync":true}"#).unwrap();
        assert!(!old.file_drag);
        assert!(!Options::default().file_drag);

        // Only the value `true` turns it on. Nothing else does, and nothing is an error.
        for raw in [r#""true""#, r#""on""#, "1", "null", "[]", "{}", "false", r#""""#] {
            let opts: Options = serde_json::from_str(&format!(r#"{{"fileDrag":{raw}}}"#)).unwrap();
            assert!(!opts.file_drag, "value {raw}");
        }
        let on: Options = serde_json::from_str(r#"{"fileDrag":true}"#).unwrap();
        assert!(on.file_drag);
        let snake: Options = serde_json::from_str(r#"{"file_drag":true}"#).unwrap();
        assert!(snake.file_drag);
        assert_eq!(serde_json::to_value(&on).unwrap()["fileDrag"], true);
        assert_eq!(serde_json::to_value(Options::default()).unwrap()["fileDrag"], false);

        // An older version reads a file that this one wrote: it ignores keys it does not know
        // (no `deny_unknown_fields`, in 0.8.5 as here), so the rest of the settings is kept.
        let written = serde_json::to_string(&Options { clipboard_max_file_mb: 500, ..on.clone() }).unwrap();
        let with_future_key = written.replacen('{', r#"{"aKeyFromALaterVersion":[1,2],"#, 1);
        let reread: Options = serde_json::from_str(&with_future_key).unwrap();
        assert_eq!(reread, Options { clipboard_max_file_mb: 500, ..on.clone() });

        // It is kept across a restart with the rest of the settings.
        let dir = std::env::temp_dir().join(format!("seam-file-drag-{}", Uuid::new_v4()));
        let mut config = Config::load_or_create(&dir, None, None).unwrap();
        assert!(!config.options.file_drag);
        config.options.file_drag = true;
        config.save(&dir).unwrap();
        assert!(Config::load_or_create(&dir, None, None).unwrap().options.file_drag);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn update_channel_defaults_to_stable_and_survives_a_save() {
        // A config written before 0.8.4 has no such key.
        let old: Options = serde_json::from_str(r#"{"clipboardSync":true}"#).unwrap();
        assert_eq!(old.update_channel, UpdateChannel::Stable);
        assert_eq!(Options::default().update_channel, UpdateChannel::Stable);

        // Only the exact word opts in. Anything else is Stable and never an error, so a damaged
        // or future value cannot make the whole settings file unreadable.
        for raw in [r#""stable""#, r#""Beta""#, r#""nightly""#, r#""""#, "null", "7", "true", "[]", "{}"] {
            let opts: Options =
                serde_json::from_str(&format!(r#"{{"updateChannel":{raw}}}"#)).unwrap();
            assert_eq!(opts.update_channel, UpdateChannel::Stable, "value {raw}");
        }
        let beta: Options = serde_json::from_str(r#"{"updateChannel":"beta"}"#).unwrap();
        assert_eq!(beta.update_channel, UpdateChannel::Beta);
        let snake: Options = serde_json::from_str(r#"{"update_channel":"beta"}"#).unwrap();
        assert_eq!(snake.update_channel, UpdateChannel::Beta);

        // The UI reads and writes it as `updateChannel`.
        let json = serde_json::to_value(&beta).unwrap();
        assert_eq!(json["updateChannel"], "beta");
        assert_eq!(serde_json::to_value(Options::default()).unwrap()["updateChannel"], "stable");

        // It is kept across a restart with the rest of the settings.
        let dir = std::env::temp_dir().join(format!("seam-update-channel-{}", Uuid::new_v4()));
        let mut config = Config::load_or_create(&dir, None, None).unwrap();
        assert_eq!(config.options.update_channel, UpdateChannel::Stable);
        config.options.update_channel = UpdateChannel::Beta;
        config.save(&dir).unwrap();
        let reloaded = Config::load_or_create(&dir, None, None).unwrap();
        assert_eq!(reloaded.options.update_channel, UpdateChannel::Beta);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn options_migrate_legacy_swap_cmd_ctrl_and_serialize_v2_camel_case() {
        // Legacy v0.1 snake_case `swap_cmd_ctrl: false` -> ModifierLayout::None, combine_devices: true.
        let snake = r#"{"swap_cmd_ctrl":false,"corner_deadzone":8,"clipboard_sync":true,"start_at_login":true,"port":24900}"#;
        let opts: Options = serde_json::from_str(snake).unwrap();
        assert!(opts.combine_devices);
        assert_eq!(opts.modifier_layout, ModifierLayout::None);
        assert_eq!(opts.corner_deadzone, 8);
        assert!(opts.clipboard_sync);
        assert!(opts.start_at_login);
        assert_eq!(opts.port, 24900);
        assert_eq!(opts.hotkey, DEFAULT_EMERGENCY_HOTKEY);

        // Legacy v0.1 camelCase `swapCmdCtrl: true` -> ModifierLayout::Positional.
        let legacy_true: Options = serde_json::from_str(r#"{"swapCmdCtrl":true}"#).unwrap();
        assert!(legacy_true.combine_devices);
        assert_eq!(legacy_true.modifier_layout, ModifierLayout::Positional);

        // Legacy v0.1 camelCase `swapCmdCtrl: false` -> ModifierLayout::None.
        let legacy_false: Options = serde_json::from_str(r#"{"swapCmdCtrl":false}"#).unwrap();
        assert!(legacy_false.combine_devices);
        assert_eq!(legacy_false.modifier_layout, ModifierLayout::None);

        // Explicit v0.2 `modifierLayout` overrides legacy `swapCmdCtrl`.
        let v2_opts: Options = serde_json::from_str(
            r#"{"combineDevices":false,"modifierLayout":"ctrlCmdSwap","swapCmdCtrl":false}"#,
        )
        .unwrap();
        assert!(!v2_opts.combine_devices);
        assert_eq!(v2_opts.modifier_layout, ModifierLayout::CtrlCmdSwap);

        // Serialization uses v0.2 camelCase fields.
        let camel_json = serde_json::to_string(&v2_opts).unwrap();
        assert!(camel_json.contains("\"combineDevices\":false"));
        assert!(camel_json.contains("\"modifierLayout\":\"ctrlCmdSwap\""));
        assert!(camel_json.contains("\"cornerDeadzone\""));
        assert!(camel_json.contains("\"clipboardSync\""));
        assert!(camel_json.contains("\"clipboardMaxFileMb\":2048"));
        assert!(camel_json.contains("\"startAtLogin\""));
        assert!(!camel_json.contains("swapCmdCtrl"));

        let custom_max: Options = serde_json::from_str(
            r#"{"clipboardSync":true,"clipboardMaxFileMb":500}"#,
        )
        .unwrap();
        assert!(custom_max.clipboard_sync);
        assert_eq!(custom_max.clipboard_max_file_mb, 500);

        let roundtrip: Options = serde_json::from_str(&camel_json).unwrap();
        assert_eq!(roundtrip, v2_opts);
    }

    #[test]
    fn config_migrates_legacy_v1_space_options_and_options() {
        let id = Uuid::from_u128(99);
        let raw_false = format!(
            r#"{{
                "hostId": "{id}",
                "hostName": "OldPC",
                "spaceOptions": {{ "version": 3, "updatedBy": "{id}", "swapCmdCtrl": false }},
                "options": {{ "swapCmdCtrl": false, "cornerDeadzone": 6 }}
            }}"#
        );
        let cfg: Config = serde_json::from_str(&raw_false).unwrap();
        assert_eq!(cfg.options.modifier_layout, ModifierLayout::None);
        assert!(cfg.options.combine_devices);
        let so = cfg.space_options.expect("space_options");
        assert_eq!(so.version, 3);
        assert_eq!(so.modifier_layout, ModifierLayout::None);
        assert!(so.combine_devices);

        let raw_true = format!(
            r#"{{
                "hostId": "{id}",
                "hostName": "OldPC",
                "spaceOptions": {{ "version": 4, "updatedBy": "{id}", "swapCmdCtrl": true }},
                "options": {{ "swapCmdCtrl": true }}
            }}"#
        );
        let cfg2: Config = serde_json::from_str(&raw_true).unwrap();
        assert_eq!(cfg2.options.modifier_layout, ModifierLayout::Positional);
        assert_eq!(
            cfg2.space_options.unwrap().modifier_layout,
            ModifierLayout::Positional
        );
    }

    #[test]
    fn config_load_sanitizes_out_of_range_versions_and_profiles() {
        let dir = std::env::temp_dir().join(format!("seam-cfg-san-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let id = Uuid::from_u128(42);
        let ceiling = MAX_WIRE_VERSION;
        let raw = format!(
            r#"{{
                "hostId": "{id}",
                "hostName": "PC",
                "layout": {{ "version": {ceiling}, "updatedBy": "{id}", "placements": [] }},
                "pendingV3Layout": {{ "version": {}, "updatedBy": "{id}", "placements": [] }},
                "spaceOptions": {{ "version": {ceiling}, "updatedBy": "{id}" }},
                "layoutProfiles": [
                    {{
                        "topology": [],
                        "layout": {{ "version": {ceiling}, "updatedBy": "{id}", "placements": [] }},
                        "last_used": {ceiling}
                    }},
                    {{
                        "topology": [],
                        "layout": {{ "version": 5, "updatedBy": "{id}", "placements": [] }},
                        "last_used": {ceiling}
                    }},
                    {{
                        "topology": [],
                        "layout": {{ "version": 5, "updatedBy": "{id}", "placements": [] }},
                        "last_used": 7
                    }}
                ]
            }}"#,
            u64::MAX
        );
        fs::write(Config::file_path(&dir), raw).unwrap();
        let cfg = Config::load_or_create(&dir, None, None).unwrap();
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(cfg.layout.as_ref().unwrap().version, 0);
        assert_eq!(cfg.pending_v3_layout.as_ref().unwrap().version, 0);
        assert_eq!(cfg.space_options.as_ref().unwrap().version, 0);
        let profiles = cfg.layout_profiles.as_ref().unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].last_used, 7);
    }

    #[test]
    fn damaged_config_is_reported_with_its_path_and_left_untouched() {
        let dir = std::env::temp_dir().join(format!("seam-config-damaged-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let path = Config::file_path(&dir);
        let damaged = "{\n  \"hostId\": \"secret-value\n";
        fs::write(&path, damaged).unwrap();

        let err = Config::load_or_create(&dir, None, None).unwrap_err();
        let info = err
            .downcast_ref::<ConfigDamaged>()
            .expect("a damaged file must be a typed error");
        assert_eq!(info.path, path);
        assert_eq!(info.line, 3);
        let message = info.user_message();
        assert!(message.contains("settings file is damaged"));
        assert!(message.contains(&path.display().to_string()));
        assert!(!message.contains("secret-value"));
        assert!(!err.to_string().contains("secret-value"));

        // Never repaired, replaced or removed automatically.
        assert_eq!(fs::read_to_string(&path).unwrap(), damaged);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        let _ = fs::remove_dir_all(&dir);
    }
}
