use seam_net::{LatencySummary, PeerLinkQuality, PeerNetDiagnostics};
use seam_platform::PermissionStatus;
use seam_proto::{DisplayInfo, HostId, HostInfo, Layout, Platform};
use serde::{Deserialize, Serialize};

use crate::audio::AudioSnapshot;
use crate::config::Options;

/// One-time user-facing Space security/migration notice surfaced in [`Snapshot::notice`]
/// (`"removed" | "spaceReset" | null`) and cleared via [`crate::Engine::dismiss_notice`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EngineNotice {
    /// The Space owner removed this computer from the Space.
    Removed,
    /// A legacy v0.1/v0.2-alpha owner-less Space was cleared on startup; user must create or join again.
    SpaceReset,
}

/// Why "Allow new computers" turned itself off on the owner's computer ([`Snapshot::joins_auto_closed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum JoinsAutoClosed {
    /// A computer joined: the reason joining was open is served.
    Joined,
    /// Joining stayed open for the whole time allowed and nothing joined.
    Timeout,
}

/// What the owner should do about the join code ([`Snapshot::code_advice`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CodeAdvice {
    /// The code was made by 0.8.4 or older, which announced it on the network in a form that
    /// could be worked out (SEAM-08-22). A new code is recommended; nothing is blocked.
    Recommended,
    /// A computer was removed and Seam could not make a new code by itself, because the
    /// Space password is not stored on this computer. Joining stays closed until there is one.
    Required,
}

/// Authorized member entry in [`SpaceSnapshot::members`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceMemberSnapshot {
    pub host_id: HostId,
    pub name: String,
    pub os: Platform,
    pub online: bool,
}

fn default_true() -> bool {
    true
}

/// Local host summary in [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalHostSnapshot {
    pub id: HostId,
    pub name: String,
    pub os: Platform,
    pub displays: Vec<DisplayInfo>,
    /// Whether this computer's OS display arrangement is locked (`true` = moves as one rigid block
    /// and Seam never modifies its OS display arrangement).
    #[serde(default = "default_true")]
    pub lock_arrangement: bool,
}

impl From<&HostInfo> for LocalHostSnapshot {
    fn from(h: &HostInfo) -> Self {
        Self {
            id: h.id,
            name: h.name.clone(),
            os: Platform::from_wire(h.os),
            displays: h.displays.clone(),
            lock_arrangement: true,
        }
    }
}

/// Active Space metadata and membership list in [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceSnapshot {
    /// The join code. Empty on a member once the owner may have changed it: only the owner's
    /// computer knows the current one.
    pub code: String,
    pub name: String,
    pub is_owner: bool,
    pub owner_id: HostId,
    pub allow_joins: bool,
    pub has_password: bool,
    pub members: Vec<SpaceMemberSnapshot>,
}

/// Relative protocol version of an incompatible Space member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PeerCompatibility {
    Older,
    Newer,
}

/// Where the repeated latency bursts on a link come from, as far as this computer can tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LinkHint {
    /// Only this peer's link has bursts while another link of ours is calm: the peer's side.
    PeerUnstable,
    /// Every link of this computer has bursts: this computer's side.
    LocalUnstable,
    /// The link has bursts and nothing tells which side they come from.
    Unstable,
    /// The peer is a Mac and the link is held up in the rhythm of AWDL, Apple's peer-to-peer
    /// Wi-Fi (Handoff, AirPlay Receiver): that Mac's radio keeps leaving the network's channel.
    PeerAwdl,
    /// This computer is a Mac, its `awdl0` interface is sending and its links are held up in
    /// the same seconds: its own radio keeps leaving the network's channel.
    LocalAwdl,
}

/// Outgoing transport is observed directly. Incoming fallback is an estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SlowDirection {
    Out,
    In,
    Both,
}

/// Local observation of sustained fallback on this connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlowChannel {
    /// Unix milliseconds when the episode began, before the display delay.
    pub since_ms: u64,
    /// Absent during outgoing recovery with no incoming episode, or in older snapshots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<SlowDirection>,
}

/// Known peer summary in [`Snapshot`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerSnapshot {
    pub id: HostId,
    pub name: String,
    pub os: Platform,
    #[serde(default)]
    pub input_status: seam_proto::InputAvailability,
    pub online: bool,
    pub latency_ms: Option<f64>,
    /// Remote IP of the live control connection. Absent when offline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<std::net::IpAddr>,
    /// Protocol mismatch reported by an authenticated Space member, until it reconnects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<PeerCompatibility>,
    /// Live path quality metrics (`rttMs`, `jitterMs`, `lossPct`, `transport`) when online.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<PeerLinkQuality>,
    /// Set while this peer's link keeps having latency bursts, and for five minutes after an
    /// AWDL session was recognised on it. Absent on a steady link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_hint: Option<LinkHint>,
    /// Sustained fallback in either direction, independent of tips.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_channel: Option<SlowChannel>,
    pub displays: Vec<DisplayInfo>,
    /// Whether this peer's OS display arrangement is locked (`true` = rigid block).
    #[serde(default = "default_true")]
    pub lock_arrangement: bool,
}

/// OS permission status serialized in camelCase for the UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionsSnapshot {
    pub accessibility: bool,
    pub input_monitoring: bool,
    pub elevated: bool,
    pub note: Option<String>,
    /// True when the local OS input capture hooks/tap are currently running and healthy.
    #[serde(default)]
    pub capture_active: bool,
    /// True when OS preflight reports permissions granted yet capture tap creation still failed
    /// (macOS TCC requires restarting the app process for Input Monitoring to take effect).
    #[serde(default)]
    pub needs_restart: bool,
}

impl From<PermissionStatus> for PermissionsSnapshot {
    fn from(p: PermissionStatus) -> Self {
        Self {
            accessibility: p.accessibility,
            input_monitoring: p.input_monitoring,
            elevated: p.elevated,
            note: p.note,
            capture_active: false,
            needs_restart: false,
        }
    }
}

/// Direction of a clipboard bulk transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferDirection {
    In,
    Out,
}

/// Lifecycle state of a clipboard bulk transfer surfaced in [`Snapshot::transfers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferState {
    Offered,
    SourceOffline,
    Queued,
    Active,
    Done,
    Failed,
    Cancelled,
}

impl TransferState {
    /// Returns `true` for terminal states (`Done`, `Failed`, `Cancelled`).
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Done | Self::Failed | Self::Cancelled | Self::SourceOffline
        )
    }
}

/// Progress snapshot for an active or recently-completed clipboard transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferSnapshot {
    pub id: String,
    pub name: String,
    pub bytes: u64,
    pub total: u64,
    pub peer: HostId,
    pub direction: TransferDirection,
    pub state: TransferState,
}

/// Complete camelCase JSON snapshot of engine state consumed by the Tauri UI and `seam-cli status`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub local: LocalHostSnapshot,
    pub space: Option<SpaceSnapshot>,
    pub peers: Vec<PeerSnapshot>,
    pub layout: Layout,
    #[serde(default)]
    pub arrangement_notice: Option<ArrangementNotice>,
    /// Space-wide focus host ID (identical on all connected hosts in the Space).
    pub active_host: HostId,
    pub permissions: PermissionsSnapshot,
    pub options: Options,
    /// Active and recently-finished clipboard transfers (`done`/`failed` retained ~10 s).
    #[serde(default)]
    pub transfers: Vec<TransferSnapshot>,
    /// One-time Space notice (`"removed"` | `"spaceReset"` | `null`), cleared via `dismiss_notice()`.
    #[serde(default)]
    pub notice: Option<EngineNotice>,
    /// Live Space audio streaming configuration, state, latency, and active sources.
    #[serde(default)]
    pub audio: AudioSnapshot,
    /// Advisory network/environment hints for the UI (e.g. `["awdl"]` when macOS AWDL is active).
    #[serde(default)]
    pub hints: Vec<String>,
    /// True when joining was automatically closed because the owner removed a member.
    #[serde(default)]
    pub joins_closed_by_removal: bool,
    /// Set on the owner while joining is closed because it closed by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joins_auto_closed: Option<JoinsAutoClosed>,
    /// Owner only: a new join code is recommended or needed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_advice: Option<CodeAdvice>,
    /// Host ID of a remote peer that switched `audio_output_host` so that this computer began
    /// sending system audio (cleared when audio stops sending, changed locally, or dismissed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_redirected_by: Option<HostId>,
    /// Set when the saved Space could not start its network at launch (for example the port is
    /// taken). The Space is shown, but nothing can connect until Seam is restarted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_error: Option<String>,
    /// The computer whose screen edges are off ("Stay here"): always the one the cursor is on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stay: Option<StaySnapshot>,
    /// The computers in the order the jump hotkeys number them.
    #[serde(default)]
    pub jump_order: Vec<HostId>,
}

/// "Stay here" is on for `host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StaySnapshot {
    pub host: HostId,
    /// On by itself because a full-screen app is in front there, not by the user's switch.
    #[serde(default)]
    pub auto: bool,
}

/// Why Arrange last changed its live display topology.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ArrangementNotice {
    Restored,
    Automatic,
}

/// Live latency, jitter, gap, and injection-time diagnostics returned by [`crate::Engine::diagnostics`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EngineDiagnostics {
    pub inject_latency: LatencySummary,
    pub peers: Vec<PeerNetDiagnostics>,
}

/// Events published by [`crate::Engine::subscribe`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum EngineEvent {
    /// The named host kept its OS-reported display arrangement after an Apply.
    LayoutApplyError {
        layout_version: u64,
        host: HostId,
        message: String,
    },
    /// Any field of `Engine::snapshot()` changed (peers, space, layout, displays, options).
    SnapshotChanged,
    /// Space-wide focus moved to a different host.
    ActiveHostChanged,
    /// A previously online peer disconnected or timed out on heartbeat.
    PeerDisconnected { name: String },
    /// A peer was rejected due to an incompatible Seam protocol version (e.g. v0.2 vs v0.3).
    VersionMismatch {
        local: u16,
        remote: u16,
        #[serde(default, rename = "hostId")]
        host_id: Option<HostId>,
        message: String,
    },
    /// Non-fatal runtime/network error to surface to the user (e.g., wrong join code, dial failure).
    Error(String),
    /// A hotkey could not do what it was asked (`jump:unavailable`, `jump:drag`, `stay:old`,
    /// ...). `host` is the computer the message is about, when there is one.
    Cue {
        code: String,
        #[serde(default)]
        host: Option<HostId>,
    },
    /// The clipboard history changed. Says nothing about its content: the window asks for the
    /// list while it shows it.
    ClipboardHistoryChanged,
    /// The hotkey asks for the window, on the clipboard history.
    OpenClipboardHistory,
}

/// One line of the clipboard history, for the window. Never part of the snapshot or of a log,
/// so it has no `Debug`.
#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardHistoryItem {
    pub id: u64,
    /// `"text"` or `"image"`.
    pub kind: &'static str,
    /// The start of a text on one line. Content: to be shown as text, never as markup.
    pub preview: String,
    pub source: ClipboardHistorySource,
    pub age_ms: u64,
    pub bytes: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// A `data:image/png` URL.
    pub thumbnail: Option<String>,
    /// `false`: it was too large to keep and cannot be put back.
    pub restorable: bool,
}

#[derive(Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardHistorySource {
    pub local: bool,
    /// The other computer's name. `None` when it is no longer in the Space.
    pub name: Option<String>,
}
