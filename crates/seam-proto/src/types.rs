use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::clipboard::ClipboardMeta;
use crate::input::ScrollEvent;

/// Wire protocol version negotiated in [`Message::Hello`] and [`Message::JoinRequest`].
pub const PROTOCOL_VERSION: u16 = 8;

/// Format a clear user-facing error message when a peer runs an incompatible protocol version
/// (e.g., Seam v0.2 protocol v3 connecting to v0.3 protocol v4).
pub fn protocol_version_mismatch_message(local: u16, remote: u16) -> String {
    format!(
        "Seam version mismatch (this computer uses protocol v{local}, peer uses v{remote}). Please update Seam on all computers."
    )
}

/// Stable per-installation host identifier stored in local config.
pub type HostId = Uuid;

/// Operating system of a Seam host **as protocol 8 writes it**.
///
/// Frozen at two values: postcard writes the variant index, and every released 0.8 computer
/// drops a frame that holds a third one (`Hello`, `JoinRequest`, and the signed member list,
/// which no older member could read any more). A Linux computer therefore says `Windows`
/// here, which is also the right answer to what older code asks of this type: the PC key
/// layout, and "is the peer a Mac". What a computer really runs is [`Platform`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Os {
    Windows,
    MacOs,
}

/// What a computer really runs. Never inside a protocol-8 message: it is known locally, shown
/// in the interface and kept in `config.json`. A peer learns it from the platform beacon
/// (`seam_core::platform_beacon`); without one it is [`Platform::from_wire`] of the peer's `Os`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
}

impl Platform {
    /// The value this platform puts into protocol-8 messages.
    pub const fn wire_os(self) -> Os {
        match self {
            Self::Windows | Self::Linux => Os::Windows,
            Self::MacOs => Os::MacOs,
        }
    }

    /// What a peer is taken for when it has announced nothing more than its wire `Os`.
    pub const fn from_wire(os: Os) -> Self {
        match os {
            Os::Windows => Self::Windows,
            Os::MacOs => Self::MacOs,
        }
    }
}

impl From<Os> for Platform {
    fn from(os: Os) -> Self {
        Self::from_wire(os)
    }
}

/// Space-wide cross-OS modifier remapping policy.
///
/// Applied **exactly once**, by the host that captured the physical key, based on
/// `(source_os, target_os)`. Same-OS forwarding is always identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ModifierLayout {
    /// Align bottom-row physical modifier positions between Windows (`Ctrl · Win · Alt`) and
    /// macOS (`Control · Option · Command`): Win ⇄ Option and Alt ⇄ Command on both sides;
    /// Control stays Control.
    #[default]
    Positional,
    /// Legacy v0.1 behaviour: swap Control ⇄ Command/Win across OS boundaries; Alt/Option unchanged.
    #[serde(alias = "ctrl_cmd_swap")]
    CtrlCmdSwap,
    /// No remapping (raw USB HID usages passed through unchanged).
    None,
}

/// Physical display geometry and metadata in its host's own logical desktop coordinate space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisplayInfo {
    /// Stable-ish OS identifier (`CGDirectDisplayID` on macOS, hash of device name on Windows).
    pub id: u32,
    /// Human-readable display name (e.g. `"DELL U2720Q"`, `"Built-in Retina Display"`).
    pub name: String,
    /// X position in that host's own desktop coordinate space (logical units; primary top-left is 0).
    #[serde(alias = "local_x")]
    pub local_x: i32,
    /// Y position in that host's own desktop coordinate space (logical units; primary top-left is 0).
    #[serde(alias = "local_y")]
    pub local_y: i32,
    /// Logical width (Quartz points on macOS, DIP on Windows).
    pub width: u32,
    /// Logical height (Quartz points on macOS, DIP on Windows).
    pub height: u32,
    /// Physical pixels per logical unit (e.g. `1.0`, `1.5`, `2.0`).
    pub scale: f32,
    /// Whether this is the host's primary display.
    pub primary: bool,
}

/// Static + dynamic description of a host participating in a Space.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostInfo {
    pub id: HostId,
    pub name: String,
    pub os: Os,
    pub displays: Vec<DisplayInfo>,
}

/// Mouse button identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// Position and logical dimensions of one host's display on the shared global 2D canvas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    pub host: HostId,
    #[serde(default, alias = "display_id")]
    pub display_id: u32,
    pub gx: i32,
    pub gy: i32,
    pub w: u32,
    pub h: u32,
}

impl Placement {
    /// Left global X coordinate as `i64` (avoids `i32` overflow in geometry math).
    #[inline]
    pub fn left(&self) -> i64 {
        i64::from(self.gx)
    }

    /// Right global X coordinate (`gx + w`) as `i64`.
    #[inline]
    pub fn right(&self) -> i64 {
        i64::from(self.gx) + i64::from(self.w)
    }

    /// Top global Y coordinate as `i64`.
    #[inline]
    pub fn top(&self) -> i64 {
        i64::from(self.gy)
    }

    /// Bottom global Y coordinate (`gy + h`) as `i64`.
    #[inline]
    pub fn bottom(&self) -> i64 {
        i64::from(self.gy) + i64::from(self.h)
    }
}

/// Full replicated 2D monitor layout across all hosts in a Space.
///
/// Conflict resolution uses `(version, updated_by)` lexicographical order:
/// higher `version` wins; equal `version` breaks ties by higher `updated_by` [`HostId`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Layout {
    pub version: u64,
    /// Host that authored this layout version (used as deterministic tie-breaker on equal versions).
    #[serde(default, alias = "updated_by")]
    pub updated_by: HostId,
    pub placements: Vec<Placement>,
    /// Per-host `lockArrangement` ("Don't change this computer's display arrangement") setting.
    ///
    /// Hosts absent from this map default to `true` (locked) for safety on existing/migrated
    /// setups so Seam never modifies a host's OS display arrangement unless explicitly unlocked.
    #[serde(default, alias = "host_locks")]
    pub host_locks: BTreeMap<HostId, bool>,
}

impl Layout {
    /// Create a new layout with explicit version, author, and placements (all hosts locked by default).
    pub fn new(version: u64, updated_by: HostId, placements: Vec<Placement>) -> Self {
        Self {
            version,
            updated_by,
            placements,
            host_locks: BTreeMap::new(),
        }
    }

    /// Return a copy of this layout with explicit per-host `lockArrangement` flags.
    pub fn with_host_locks(mut self, host_locks: BTreeMap<HostId, bool>) -> Self {
        self.host_locks = host_locks;
        self
    }

    /// Returns `true` if `host`'s OS display arrangement is locked (default `true` when unset).
    #[inline]
    pub fn is_host_locked(&self, host: HostId) -> bool {
        self.host_locks.get(&host).copied().unwrap_or(true)
    }

    /// Set `lockArrangement` for `host`.
    #[inline]
    pub fn set_host_locked(&mut self, host: HostId, locked: bool) {
        self.host_locks.insert(host, locked);
    }
}

/// One online display in the sorted topology signature. Scale uses the exact
/// bits advertised in DisplayInfo. OS-relative origins are arrangement data.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopologyDisplay {
    pub host: HostId,
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
    pub scale_bits: u32,
}

/// An explicitly applied layout and the display inventory it was saved for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutProfile {
    pub topology: Vec<TopologyDisplay>,
    pub layout: Layout,
    /// Replicated logical revision of the most recent Apply or restore.
    pub last_used: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TopologyUpdate {
    Automatic,
    Restored,
    Saved,
}

fn default_true() -> bool {
    true
}

/// Replicated Space-wide options shared across all hosts alongside [`Layout`].
///
/// Conflict resolution uses the same `(version, updated_by)` lexicographical last-writer-wins
/// rule as [`Layout`]: higher `version` wins; equal `version` breaks ties by higher `updated_by`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceOptions {
    pub version: u64,
    /// Host that authored this options version (tie-breaker on equal versions).
    #[serde(default, alias = "updated_by")]
    pub updated_by: HostId,
    /// When `true` (default), input devices on every computer in the Space drive the single
    /// active focus host. When `false`, local input on a non-focus computer takes focus back.
    #[serde(default = "default_true", alias = "combine_devices")]
    pub combine_devices: bool,
    /// Cross-OS modifier key remapping policy (default [`ModifierLayout::Positional`]).
    #[serde(default, alias = "modifier_layout")]
    pub modifier_layout: ModifierLayout,
    /// Optional Space-wide audio output sink host (`None` = audio streaming off).
    /// Any Space member may set or clear this option.
    #[serde(default, alias = "audio_output_host")]
    pub audio_output_host: Option<HostId>,
}

impl SpaceOptions {
    /// Create replicated Space options with explicit version, author, and v0.2 settings.
    pub fn new(
        version: u64,
        updated_by: HostId,
        combine_devices: bool,
        modifier_layout: ModifierLayout,
    ) -> Self {
        Self {
            version,
            updated_by,
            combine_devices,
            modifier_layout,
            audio_output_host: None,
        }
    }

    /// Return a copy of these options with `audio_output_host` set.
    pub fn with_audio_output_host(mut self, audio_output_host: Option<HostId>) -> Self {
        self.audio_output_host = audio_output_host;
        self
    }
}

/// Authoritative Space-wide focus state replicated across all hosts.
///
/// Conflict resolution uses `(epoch, host)` lexicographical order: higher `epoch` wins;
/// equal `epoch` breaks ties by higher `host` [`HostId`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FocusState {
    pub host: HostId,
    /// Host whose pointer crossed the edge, or the new focus host after a focus take.
    pub driver: HostId,
    pub epoch: u64,
}

impl FocusState {
    pub const fn new(host: HostId, epoch: u64) -> Self {
        Self {
            host,
            epoch,
            driver: host,
        }
    }
}

/// One authorized member in a Space's owner-signed membership list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceMember {
    #[serde(alias = "host_id")]
    pub host_id: HostId,
    pub name: String,
    pub os: Os,
    /// 32-byte X25519 static Noise public key uniquely identifying this install.
    #[serde(alias = "static_pub")]
    pub static_pub: [u8; 32],
    /// Unix timestamp (seconds since epoch) when the owner admitted this member.
    #[serde(alias = "added_at")]
    pub added_at: u64,
}

/// Owner-signed authoritative Space membership and security state replicated across all members.
///
/// Members verify `signature` against the `owner_signing_pub` pinned at join time; higher
/// `version` strictly wins.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SpaceState {
    #[serde(alias = "space_id")]
    pub space_id: Uuid,
    /// Friendly Space name set by the creator.
    pub name: String,
    /// Owner's host ID.
    #[serde(alias = "owner_id")]
    pub owner_id: HostId,
    /// Owner's 32-byte Ed25519 verifying key (pinned by members at join time).
    #[serde(alias = "owner_signing_pub")]
    pub owner_signing_pub: [u8; 32],
    /// Whether the owner currently admits new computers into the Space.
    #[serde(alias = "allow_joins")]
    pub allow_joins: bool,
    /// Whether joining this Space currently requires a password.
    #[serde(alias = "has_password")]
    pub has_password: bool,
    /// Authorized Space members.
    pub members: Vec<SpaceMember>,
    /// Strictly monotonically increasing version bumped by the owner on every mutation.
    pub version: u64,
    /// 64-byte Ed25519 signature over the canonical domain-separated encoding of all fields above.
    pub signature: Vec<u8>,
}

/// Reply sent by a peer to a joining computer after a Mode-Join Noise `XXpsk3` handshake.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JoinReply {
    /// Owner admitted the joiner, signed the updated `SpaceState`, and issued the Space's
    /// persistent 32-byte member PSK (survives future join password/code changes).
    Accepted {
        space_state: SpaceState,
        member_psk: [u8; 32],
    },
    /// Responder is a Space member, not the owner; the owner must be online to admit new peers.
    NotOwner,
    /// Owner has disabled new joins (`allow_joins == false`).
    JoinsClosed,
    /// Protocol version mismatch.
    VersionMismatch { local: u16, remote: u16 },
    /// Other rejection reason.
    Rejected(String),
}

impl std::fmt::Debug for JoinReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Accepted { space_state, .. } => f
                .debug_struct("Accepted")
                .field("space_state", space_state)
                .field("member_psk", &"[REDACTED]")
                .finish(),
            Self::NotOwner => f.write_str("NotOwner"),
            Self::JoinsClosed => f.write_str("JoinsClosed"),
            Self::VersionMismatch { local, remote } => f
                .debug_struct("VersionMismatch")
                .field("local", local)
                .field("remote", remote)
                .finish(),
            Self::Rejected(reason) => f.debug_tuple("Rejected").field(reason).finish(),
        }
    }
}

/// Reason a Mode-Member connection was rejected after Noise `XXpsk3`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemberRejectReason {
    /// This peer's static key is no longer present in the owner-signed member list.
    Removed,
    /// This peer is not an authorized member of the Space.
    NotMember,
}

/// Loss-tolerant cumulative relative motion sample sent over the encrypted UDP channel
/// (or over TCP as fallback when UDP is blocked).
///
/// `cum_dx` and `cum_dy` are the running `f64` sum of all deltas this forwarder has sent in
/// `epoch`. The focus host applies `(cum - last_cum)` for strictly increasing `seq` values so
/// dropped or reordered datagrams self-heal with zero head-of-line blocking.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Motion {
    /// Focus epoch this cumulative delta stream belongs to.
    pub epoch: u64,
    /// Strictly increasing per-epoch sequence number from this forwarder (starts at 1).
    pub seq: u64,
    /// Cumulative logical X delta sent in `epoch`.
    pub cum_dx: f64,
    /// Cumulative logical Y delta sent in `epoch`.
    pub cum_dy: f64,
}

/// Current eligibility for receiving shared input.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InputAvailability {
    #[default]
    Available,
    Asleep,
    Unavailable,
}

/// Wire protocol messages exchanged between Seam peers.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Message {
    /// Initial handshake identifying protocol version, host metadata, UDP listen port,
    /// 32-byte per-connection random nonce used to derive directional UDP session keys, and
    /// the sender's latest owner-signed `SpaceState` for immediate membership convergence.
    Hello {
        version: u16,
        host: HostInfo,
        udp_port: u16,
        udp_nonce: [u8; 32],
        space_state: Option<SpaceState>,
    },
    /// Sent whenever the sender's local display configuration changes.
    Displays { displays: Vec<DisplayInfo> },
    /// Full versioned replicated layout.
    Layout(Layout),
    /// Replicated Space-wide options (versioned with the same LWW rule as [`Layout`]).
    SpaceOptions(SpaceOptions),

    // --- Space-wide single-cursor focus replication & handoff ---
    /// Replicated Space-wide focus state (`(epoch, host)` LWW).
    Focus {
        host: HostId,
        epoch: u64,
        driver: HostId,
    },
    /// Authoritative handoff from the current focus host to `to` at `epoch`, placing `to`'s
    /// real cursor at `(x, y)` in display-local logical coordinates on `display_id`.
    FocusGrant {
        epoch: u64,
        to: HostId,
        driver: HostId,
        display_id: u32,
        x: f32,
        y: f32,
    },
    /// Request from a non-focus host (`combine_devices == false`) asking the current focus host
    /// to yield focus back to `requester` at its saved cursor position `(display_id, x, y)`.
    FocusTake {
        epoch: u64,
        requester: HostId,
        display_id: u32,
        x: f32,
        y: f32,
    },
    /// Instruct the receiver to immediately release all keys and mouse buttons currently held
    /// on behalf of the sender.
    ReleaseAll,

    // --- input (reliable ordered TCP; motion uses UDP unless TCP fallback is active) ---
    /// TCP fallback carrier for [`Motion`] when UDP is blocked.
    Motion(Motion),
    /// Mouse button press or release, synchronized with the forwarder's cumulative motion state.
    MouseButton {
        epoch: u64,
        motion_seq: u64,
        cum_dx: f64,
        cum_dy: f64,
        button: Button,
        down: bool,
        hops: u8,
    },
    /// Rich scroll event carrying device class and gesture/momentum phases, synchronized with
    /// the forwarder's cumulative motion state.
    Scroll {
        epoch: u64,
        motion_seq: u64,
        cum_dx: f64,
        cum_dy: f64,
        ev: ScrollEvent,
        hops: u8,
    },
    /// Key press or release identified by USB HID Usage Page `0x07` code (`0x04` = A,
    /// `0xE0..=0xE7` = modifiers), synchronized with the forwarder's cumulative motion state.
    Key {
        epoch: u64,
        motion_seq: u64,
        cum_dx: f64,
        cum_dy: f64,
        usage: u16,
        down: bool,
        hops: u8,
    },
    /// Auto-repeat key press for an already-held USB HID Usage Page `0x07` key.
    KeyRepeat {
        epoch: u64,
        motion_seq: u64,
        cum_dx: f64,
        cum_dy: f64,
        usage: u16,
        hops: u8,
    },

    /// Heartbeat request, carrying whether the sender has observed authenticated UDP datagrams
    /// arriving from this peer (`udp_rx_seen`) so asymmetric UDP firewalls trigger TCP fallback
    /// in the blocked direction.
    Ping { t: u64, udp_rx_seen: bool },
    /// Heartbeat reply echoing `t` and carrying the replier's `udp_rx_seen`.
    Pong { t: u64, udp_rx_seen: bool },

    /// Phase 2: plain-text clipboard sync.
    Clipboard { text: String },

    /// Replicated owner-signed Space membership and security state.
    SpaceState(SpaceState),
    /// Sent by a joining computer immediately after a Mode-Join Noise `XXpsk3` handshake.
    JoinRequest { version: u16, host: HostInfo },
    /// Reply from owner/member to [`Message::JoinRequest`].
    JoinReply(JoinReply),
    /// Sent before closing a Mode-Member connection from an unauthorized or removed static key.
    MemberRejected {
        reason: MemberRejectReason,
        space_state: Option<SpaceState>,
    },

    /// Advertise this peer's separate bulk TCP listener port and per-peer 32-byte authentication
    /// token (exchanged only over an already-authenticated main peer link).
    ClipboardBulkEndpoint { port: u16, token: [u8; 32] },

    /// Metadata-only clipboard change announcement; content is pushed over the separate bulk TCP
    /// lane when focus moves to a peer.
    ClipboardOffer(ClipboardMeta),

    /// Sent by a host when applying a remote layout's OS display arrangement failed locally,
    /// so peers can surface the error while the layout falls back to the host's OS-actual layout.
    LayoutApplyError {
        layout_version: u64,
        host: HostId,
        message: String,
    },
    /// One topology per frame. Saved profiles join the Space history. A live
    /// update only reconciles peers currently observing that exact inventory.
    TopologyLayout { profile: LayoutProfile, update: TopologyUpdate },

    /// Cancel one bulk transfer, scoped to the authenticated peer and originating host.
    ClipboardCancel {
        origin: HostId,
        transfer_id: u64,
        ack: bool,
    },
    /// Bounded manifest fragments share the existing control frame limit.
    ClipboardFileOffer {
        meta: ClipboardMeta,
        content_id: [u8; 32],
        transfer_id: u64,
        offset: u32,
        last: bool,
        entries: Vec<crate::PromisedEntry>,
    },
    ClipboardFileRequest {
        seq: u64,
        transfer_id: u64,
    },
    /// The source withdrew this file offer, or the receiver could not accept it.
    ClipboardFileUnavailable {
        origin: HostId,
        transfer_id: u64,
    },
    /// Input-worker status and the last invalidated focus epoch.
    Availability { serial: u64, status: InputAvailability, fence: Option<u64> },

    // --- dragging files between computers (0.8.6). An older computer cannot decode these four
    // and ends the link, so they are sent only to a peer that announced the feature
    // (`seam_core::file_drag::beacon`). See "Dragging files" in ARCHITECTURE.md. ---
    /// A file drag crossed with the grant of `epoch`: from the computer that has the files, on
    /// the input path, right behind that `FocusGrant`. Small on purpose: nothing waits for it.
    FileDragStart {
        drag_id: u64,
        epoch: u64,
        button: Button,
        total_bytes: u64,
        file_count: u32,
    },
    /// Fragments of the manifest of a drag, as for [`Message::ClipboardFileOffer`].
    FileDragOffer {
        drag_id: u64,
        transfer_id: u64,
        offset: u32,
        last: bool,
        entries: Vec<crate::PromisedEntry>,
    },
    /// Optional picture of what is dragged: PNG, at most [`MAX_FILE_DRAG_PICTURE_BYTES`].
    FileDragPicture { drag_id: u64, png: Vec<u8> },
    /// What happened to a drag, either way. Plain numbers, so a later value still decodes.
    FileDragNote { drag_id: u64, kind: u8, detail: u8 },
}

/// Largest picture a [`Message::FileDragPicture`] may carry. A larger one is dropped unread.
pub const MAX_FILE_DRAG_PICTURE_BYTES: usize = 48 * 1024;

impl std::fmt::Debug for Message {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Hello {
                version,
                host,
                udp_port,
                space_state,
                ..
            } => f
                .debug_struct("Hello")
                .field("version", version)
                .field("host", host)
                .field("udp_port", udp_port)
                .field("udp_nonce", &"[REDACTED]")
                .field("space_state", space_state)
                .finish(),
            Self::Displays { displays } => {
                f.debug_struct("Displays").field("displays", displays).finish()
            }
            Self::Layout(layout) => f.debug_tuple("Layout").field(layout).finish(),
            Self::TopologyLayout { profile, update } => f.debug_struct("TopologyLayout")
                .field("profile", profile).field("update", update).finish(),
            Self::SpaceOptions(opts) => f.debug_tuple("SpaceOptions").field(opts).finish(),
            Self::Focus {
                host,
                epoch,
                driver,
            } => f
                .debug_struct("Focus")
                .field("driver", driver)
                .field("host", host)
                .field("epoch", epoch)
                .finish(),
            Self::FocusGrant {
                driver,
                epoch,
                to,
                display_id,
                x,
                y,
            } => f
                .debug_struct("FocusGrant")
                .field("driver", driver)
                .field("epoch", epoch)
                .field("to", to)
                .field("display_id", display_id)
                .field("x", x)
                .field("y", y)
                .finish(),
            Self::FocusTake {
                epoch,
                requester,
                display_id,
                x,
                y,
            } => f
                .debug_struct("FocusTake")
                .field("epoch", epoch)
                .field("requester", requester)
                .field("display_id", display_id)
                .field("x", x)
                .field("y", y)
                .finish(),
            Self::ReleaseAll => f.write_str("ReleaseAll"),
            Self::Motion(m) => f.debug_tuple("Motion").field(m).finish(),
            Self::MouseButton {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                button,
                down,
                hops,
            } => f
                .debug_struct("MouseButton")
                .field("epoch", epoch)
                .field("motion_seq", motion_seq)
                .field("cum_dx", cum_dx)
                .field("cum_dy", cum_dy)
                .field("button", button)
                .field("down", down)
                .field("hops", hops)
                .finish(),
            Self::Scroll {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                ev,
                hops,
            } => f
                .debug_struct("Scroll")
                .field("epoch", epoch)
                .field("motion_seq", motion_seq)
                .field("cum_dx", cum_dx)
                .field("cum_dy", cum_dy)
                .field("ev", ev)
                .field("hops", hops)
                .finish(),
            Self::Key {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                usage,
                down,
                hops,
            } => f
                .debug_struct("Key")
                .field("epoch", epoch)
                .field("motion_seq", motion_seq)
                .field("cum_dx", cum_dx)
                .field("cum_dy", cum_dy)
                .field("usage", usage)
                .field("down", down)
                .field("hops", hops)
                .finish(),
            Self::KeyRepeat {
                epoch,
                motion_seq,
                cum_dx,
                cum_dy,
                usage,
                hops,
            } => f
                .debug_struct("KeyRepeat")
                .field("epoch", epoch)
                .field("motion_seq", motion_seq)
                .field("cum_dx", cum_dx)
                .field("cum_dy", cum_dy)
                .field("usage", usage)
                .field("hops", hops)
                .finish(),
            Self::Ping { t, udp_rx_seen } => f
                .debug_struct("Ping")
                .field("t", t)
                .field("udp_rx_seen", udp_rx_seen)
                .finish(),
            Self::Pong { t, udp_rx_seen } => f
                .debug_struct("Pong")
                .field("t", t)
                .field("udp_rx_seen", udp_rx_seen)
                .finish(),
            Self::Clipboard { text } => f
                .debug_struct("Clipboard")
                .field("len", &text.len())
                .finish(),
            Self::SpaceState(st) => f.debug_tuple("SpaceState").field(st).finish(),
            Self::JoinRequest { version, host } => f
                .debug_struct("JoinRequest")
                .field("version", version)
                .field("host", host)
                .finish(),
            Self::JoinReply(reply) => f.debug_tuple("JoinReply").field(reply).finish(),
            Self::MemberRejected {
                reason,
                space_state,
            } => f
                .debug_struct("MemberRejected")
                .field("reason", reason)
                .field("space_state", space_state)
                .finish(),
            Self::ClipboardBulkEndpoint { port, .. } => f
                .debug_struct("ClipboardBulkEndpoint")
                .field("port", port)
                .field("token", &"[REDACTED]")
                .finish(),
            Self::ClipboardCancel {
                origin,
                transfer_id,
                ack,
            } => f
                .debug_struct("ClipboardCancel")
                .field("origin", origin)
                .field("transfer_id", transfer_id)
                .field("ack", ack)
                .finish(),
            Self::ClipboardFileOffer { meta, offset, .. } => f
                .debug_tuple("ClipboardFileOffer")
                .field(meta)
                .field(offset)
                .finish(),
            Self::ClipboardFileUnavailable {
                origin,
                transfer_id,
            } => f
                .debug_tuple("ClipboardFileUnavailable")
                .field(origin)
                .field(transfer_id)
                .finish(),
            Self::Availability { serial, status, fence } => f.debug_tuple("Availability")
                .field(serial).field(status).field(fence).finish(),
            // Never the names of files or the picture: a `Message` may be logged.
            Self::FileDragStart { drag_id, epoch, button, total_bytes, file_count } => f
                .debug_struct("FileDragStart")
                .field("drag_id", drag_id)
                .field("epoch", epoch)
                .field("button", button)
                .field("total_bytes", total_bytes)
                .field("file_count", file_count)
                .finish(),
            Self::FileDragOffer { drag_id, offset, last, entries, .. } => f
                .debug_struct("FileDragOffer")
                .field("drag_id", drag_id)
                .field("offset", offset)
                .field("last", last)
                .field("entries", &entries.len())
                .finish(),
            Self::FileDragPicture { drag_id, png } => f
                .debug_struct("FileDragPicture")
                .field("drag_id", drag_id)
                .field("len", &png.len())
                .finish(),
            Self::FileDragNote { drag_id, kind, detail } => f
                .debug_struct("FileDragNote")
                .field("drag_id", drag_id)
                .field("kind", kind)
                .field("detail", detail)
                .finish(),
            Self::ClipboardFileRequest { seq, transfer_id } => f
                .debug_tuple("ClipboardFileRequest")
                .field(seq)
                .field(transfer_id)
                .finish(),
            Self::ClipboardOffer(meta) => f.debug_tuple("ClipboardOffer").field(meta).finish(),
            Self::LayoutApplyError {
                layout_version,
                host,
                message,
            } => f
                .debug_struct("LayoutApplyError")
                .field("layout_version", layout_version)
                .field("host", host)
                .field("message", message)
                .finish(),
        }
    }
}
