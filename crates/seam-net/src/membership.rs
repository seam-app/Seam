//! Per-install cryptographic identity (X25519 Noise static + Ed25519 owner signing),
//! owner-signed `SpaceState` verification/mutation, typed `JoinError`, and per-IP brute-force
//! backoff tracking.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Write;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use rand::RngCore;
use seam_proto::{HostId, HostInfo, JoinReply, Message, Os, SpaceMember, SpaceState, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;
use uuid::Uuid;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};
use zeroize::{Zeroize, Zeroizing};

use crate::discovery::JoinDiscoveryHandle;
use crate::secret::SpaceSecret;
use crate::transport::{noise_handshake_initiator, CONN_MODE_JOIN, HANDSHAKE_TIMEOUT};
use crate::NetError;

/// Domain separation prefix for canonical `SpaceState` Ed25519 signatures.
const SPACE_STATE_SIGN_DOMAIN: &[u8] = b"seam-space-state-v2\0";

/// Domain separation prefix for the 8-byte mDNS Space ID discovery tag.
const SPACE_ID_TAG_DOMAIN: &[u8] = b"seam-space-tag-v2\0";

/// Default sliding window for counting per-IP authentication failures (1 minute).
pub const DEFAULT_IP_BACKOFF_WINDOW: Duration = Duration::from_secs(60);

/// Default number of failures within the window before applying per-IP backoff.
pub const DEFAULT_IP_BACKOFF_THRESHOLD: usize = 5;

/// Default initial backoff duration once the threshold is reached.
pub const DEFAULT_IP_BACKOFF_BASE: Duration = Duration::from_secs(2);

/// Default maximum backoff duration per IP.
pub const DEFAULT_IP_BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Maximum number of distinct IP entries tracked simultaneously (prevents unbounded growth).
const MAX_TRACKED_IPS: usize = 1024;

/// Maximum backoff cap for per-IPv6 `/64` join-failure throttling so legitimate owner retries on
/// the same LAN subnet are not locked out for long (SEAM-08-19).
const MAX_JOIN_PREFIX_BACKOFF: Duration = Duration::from_secs(30);

/// Maximum backoff cap for global join-failure throttling so legitimate owner retries are never
/// locked out for long even under distributed/rotated probing (SEAM-08-19).
const MAX_JOIN_GLOBAL_BACKOFF: Duration = Duration::from_secs(15);

/// Global join-failure threshold multiplier relative to per-IP `threshold` (default `5 * 3 = 15`).
const JOIN_GLOBAL_THRESHOLD_MULT: usize = 3;

/// Maximum authorized members permitted in a single Space (`SpaceState` stays well below 64 KiB).
pub const MAX_SPACE_MEMBERS: usize = 64;

/// Maximum UTF-8 byte length for Space names and member/host names.
pub const MAX_NAME_LEN: usize = 128;

/// Maximum distinct candidate addresses dialed during a single `join_space_discover_and_dial` call.
const MAX_JOIN_DIAL_ATTEMPTS: usize = 16;

/// Sanitize an untrusted human-readable name (host, display, or Space): strip ASCII/Unicode
/// control characters, trim whitespace, truncate safely on a UTF-8 boundary to `max_bytes`, and
/// fall back to `fallback` if empty.
pub fn sanitize_name(raw: &str, max_bytes: usize, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    if trimmed.len() <= max_bytes {
        return trimmed.to_string();
    }
    let mut cut = max_bytes;
    while cut > 0 && !trimmed.is_char_boundary(cut) {
        cut -= 1;
    }
    let out = trimmed[..cut].trim_end();
    if out.is_empty() {
        fallback.to_string()
    } else {
        out.to_string()
    }
}

static IDENTITY_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Typed Space join errors surfaced directly to the UI as camelCase error codes
/// (`"wrongCredentials"`, `"ownerOffline"`, `"joinsClosed"`, `"versionMismatch"`, ...).
///
/// None of these is sent over the network as such. The joiner works every one out from what it
/// can observe: which mDNS advertisements carry the tag of the typed code, whether a TCP
/// connection opens, at which step the other side closes it, and the owner's encrypted reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(rename_all = "camelCase")]
pub enum JoinError {
    /// A directly dialled address rejected the join. The code only selects a Space through mDNS,
    /// so over a typed address a wrong code and a wrong password cannot be told apart.
    #[error("wrongCredentials")]
    WrongCredentials,
    /// Space owner is not currently online to admit this computer.
    #[error("ownerOffline")]
    OwnerOffline,
    /// Owner has turned off "Allow new computers to join".
    #[error("joinsClosed")]
    JoinsClosed,
    /// Peer is running an incompatible Seam protocol version (e.g. v0.2 vs v0.3).
    #[error("versionMismatch")]
    VersionMismatch { local: u16, remote: u16 },
    /// Non-standard transport or local error message.
    #[error("{0}")]
    Other(String),
    /// A computer advertising this join code on the local network rejected the join, so the code
    /// is right and the password is not.
    #[error("wrongPassword")]
    WrongPassword,
    /// No computer on the local network advertises this join code: the code is wrong, the Space
    /// owner is off or on another network, or joining is turned off there.
    #[error("spaceNotFound")]
    SpaceNotFound,
    /// The Space owner closed the connection before the handshake: its limit on failed join
    /// attempts is active.
    #[error("tooManyAttempts")]
    TooManyAttempts,
    /// A candidate was known (advertised or typed) but no connection to it could be made.
    #[error("unreachable")]
    Unreachable,
    /// The local user cancelled the join.
    #[error("cancelled")]
    Cancelled,
    /// The owner removed this computer from the Space and has not allowed new computers since.
    /// Told only to a computer that proved the join secret (see [`JOIN_REPLY_REMOVED`]).
    #[error("removed")]
    Removed,
    /// The Space already has the largest number of computers ([`MAX_SPACE_MEMBERS`]). Told only
    /// to a computer that proved the join secret (see [`JOIN_REPLY_FULL`]).
    #[error("spaceFull")]
    SpaceFull,
}

/// Text of the owner's `JoinReply::Rejected` for a computer it removed. A reply variant of its
/// own would be a wire change that a 0.8.0 to 0.8.2 joiner cannot decode; those show this text
/// as it is, and a newer joiner recognises it and reports [`JoinError::Removed`]. Never reword
/// it: it is matched exactly. At most 160 bytes, no control characters.
pub const JOIN_REPLY_REMOVED: &str =
    "This computer was removed from the space. Turn on \"Allow new computers\" on the computer that created it, then join again.";

/// Text of the owner's `JoinReply::Rejected` when the Space is full. Same rules as
/// [`JOIN_REPLY_REMOVED`].
pub const JOIN_REPLY_FULL: &str =
    "This space is full. Remove a computer on the computer that created it, then join again.";

impl JoinError {
    /// Return the stable UI error code string for typed join errors, or `None` for `Other`.
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            Self::WrongCredentials => Some("wrongCredentials"),
            Self::OwnerOffline => Some("ownerOffline"),
            Self::JoinsClosed => Some("joinsClosed"),
            Self::VersionMismatch { .. } => Some("versionMismatch"),
            Self::Other(_) => None,
            Self::WrongPassword => Some("wrongPassword"),
            Self::SpaceNotFound => Some("spaceNotFound"),
            Self::TooManyAttempts => Some("tooManyAttempts"),
            Self::Unreachable => Some("unreachable"),
            Self::Cancelled => Some("cancelled"),
            Self::Removed => Some("removed"),
            Self::SpaceFull => Some("spaceFull"),
        }
    }

    /// Return a clear human-readable explanation suitable for displaying in the UI.
    pub fn user_message(&self) -> String {
        match self {
            Self::WrongCredentials => "Wrong code or password. Check both and try again.".to_string(),
            Self::OwnerOffline => {
                "Join through the computer that created the space. It must be on.".to_string()
            }
            Self::JoinsClosed => {
                "This space is closed to new computers. Turn on \"Allow new computers\" on the computer that created it."
                    .to_string()
            }
            Self::VersionMismatch { local, remote } => {
                seam_proto::protocol_version_mismatch_message(*local, *remote)
            }
            Self::Other(msg) => msg.clone(),
            Self::WrongPassword => "Wrong password. Check it and try again.".to_string(),
            Self::SpaceNotFound => {
                "No space found with this code. Check the code, and that the computer that created it is on and on this network."
                    .to_string()
            }
            Self::TooManyAttempts => {
                "Too many wrong attempts. Wait a minute, then try again.".to_string()
            }
            Self::Unreachable => {
                "Found the space, but it didn't answer. Check the firewall on the computer that created it."
                    .to_string()
            }
            Self::Cancelled => "Joining was cancelled.".to_string(),
            Self::Removed => JOIN_REPLY_REMOVED.to_string(),
            Self::SpaceFull => JOIN_REPLY_FULL.to_string(),
        }
    }
}

/// Long-term cryptographic identity generated once per Seam install and persisted with
/// restrictive file permissions (`0600` on Unix).
#[derive(Clone)]
pub struct NodeIdentity {
    noise_private: [u8; 32],
    noise_public: [u8; 32],
    signing_private: [u8; 32],
    signing_public: [u8; 32],
}

impl Drop for NodeIdentity {
    fn drop(&mut self) {
        self.noise_private.zeroize();
        self.signing_private.zeroize();
    }
}

impl std::fmt::Debug for NodeIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeIdentity")
            .field("noise_public", &encode_hex(&self.noise_public))
            .field("signing_public", &encode_hex(&self.signing_public))
            .finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityFile {
    version: u32,
    noise_private_hex: String,
    signing_private_hex: String,
}

impl Drop for IdentityFile {
    fn drop(&mut self) {
        self.noise_private_hex.zeroize();
        self.signing_private_hex.zeroize();
    }
}

impl NodeIdentity {
    /// Path to the persistent identity key file inside `config_dir`.
    pub fn file_path(config_dir: &Path) -> PathBuf {
        config_dir.join("identity.json")
    }

    /// Generate a fresh random X25519 + Ed25519 install identity using OS randomness.
    pub fn generate() -> Self {
        let mut noise_private = [0u8; 32];
        let mut signing_private = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut noise_private);
        rand::rngs::OsRng.fill_bytes(&mut signing_private);
        Self::from_private_bytes(noise_private, signing_private)
    }

    /// Construct an identity from raw 32-byte X25519 and Ed25519 private keys, deriving both
    /// public keys deterministically.
    pub fn from_private_bytes(noise_private: [u8; 32], signing_private: [u8; 32]) -> Self {
        let x_secret = X25519StaticSecret::from(noise_private);
        let noise_public = X25519PublicKey::from(&x_secret).to_bytes();

        let signing_key = SigningKey::from_bytes(&signing_private);
        let signing_public = signing_key.verifying_key().to_bytes();

        Self {
            noise_private,
            noise_public,
            signing_private,
            signing_public,
        }
    }

    /// Load `<config_dir>/identity.json` if present, or generate and atomically save a new
    /// identity with `0600` permissions on Unix.
    pub fn load_or_create(config_dir: &Path) -> Result<Self, NetError> {
        let path = Self::file_path(config_dir);
        if path.exists() {
            let mut raw = fs::read_to_string(&path).map_err(|e| {
                NetError::Identity(format!("failed to read {}: {e}", path.display()))
            })?;
            let parsed: Result<IdentityFile, _> = {
                let trimmed = raw.trim_start_matches('\u{feff}');
                serde_json::from_str(trimmed)
            };
            raw.zeroize();
            let file = parsed.map_err(|e| {
                NetError::Identity(format!("failed to parse {}: {e}", path.display()))
            })?;
            let mut noise_private = decode_hex_32(&file.noise_private_hex)?;
            let mut signing_private = decode_hex_32(&file.signing_private_hex)?;
            let id = Self::from_private_bytes(noise_private, signing_private);
            noise_private.zeroize();
            signing_private.zeroize();
            // Ensure existing key files and parent dir stay private on Unix.
            let _ = set_dir_restricted(config_dir);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
            }
            return Ok(id);
        }

        let id = Self::generate();
        id.save(config_dir)?;
        Ok(id)
    }

    /// Atomically persist the identity keypair to `<config_dir>/identity.json` with `0600`
    /// permissions on Unix.
    pub fn save(&self, config_dir: &Path) -> Result<(), NetError> {
        fs::create_dir_all(config_dir).map_err(|e| {
            NetError::Identity(format!(
                "failed to create config dir {}: {e}",
                config_dir.display()
            ))
        })?;
        let _ = set_dir_restricted(config_dir);
        let file = IdentityFile {
            version: 1,
            noise_private_hex: encode_hex(&self.noise_private),
            signing_private_hex: encode_hex(&self.signing_private),
        };
        let mut json = serde_json::to_string_pretty(&file)
            .map_err(|e| NetError::Identity(format!("failed to serialize identity: {e}")))?;
        let path = Self::file_path(config_dir);
        let seq = IDENTITY_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = config_dir.join(format!("identity.json.tmp.{}.{seq}", std::process::id()));
        let write_res = write_file_restricted(&tmp, json.as_bytes());
        json.zeroize();
        write_res.map_err(|e| {
            NetError::Identity(format!("failed to write {}: {e}", tmp.display()))
        })?;
        fs::rename(&tmp, &path).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            NetError::Identity(format!("failed to replace {}: {e}", path.display()))
        })?;
        Ok(())
    }

    /// Raw 32-byte X25519 static private key for Noise `XXpsk3`.
    #[inline]
    pub fn noise_private(&self) -> &[u8; 32] {
        &self.noise_private
    }

    /// 32-byte X25519 static public key.
    #[inline]
    pub fn noise_public(&self) -> &[u8; 32] {
        &self.noise_public
    }

    /// 32-byte Ed25519 verifying public key.
    #[inline]
    pub fn signing_public(&self) -> &[u8; 32] {
        &self.signing_public
    }

    /// Sign `message` with this install's Ed25519 signing key.
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        let key = SigningKey::from_bytes(&self.signing_private);
        key.sign(message).to_bytes()
    }
}

/// Restrict directory permissions to owner-only (`0700`) on Unix so config/identity metadata
/// cannot be traversed or enumerated by other local accounts.
pub fn set_dir_restricted(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

/// Write `contents` to `path`, creating it with `0600` permissions on Unix so secrets are never
/// world- or group-readable even transiently.
pub fn write_file_restricted(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.write_all(contents)?;
        file.sync_all()?;
        Ok(())
    }
}

/// Generate a fresh random 32-byte member PSK for a newly created Space.
pub fn generate_member_psk() -> [u8; 32] {
    let mut key = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut key);
    key
}

/// Compute the 8-byte Space ID discovery tag (`SHA-256("seam-space-tag-v2\0" || space_id)[..8]`)
/// formatted as 16 lowercase hex chars for mDNS TXT records.
pub fn compute_space_id_tag_hex(space_id: Uuid) -> String {
    let mut h = Sha256::new();
    h.update(SPACE_ID_TAG_DOMAIN);
    h.update(space_id.as_bytes());
    let digest = h.finalize();
    encode_hex(&digest[..8])
}

/// Lowercase hex encoding helper.
pub fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

/// Decode a 64-character hex string into a fixed 32-byte array.
pub fn decode_hex_32(hex: &str) -> Result<[u8; 32], NetError> {
    let hex = hex.trim();
    if hex.len() != 64 {
        return Err(NetError::Identity(format!(
            "expected 64 hex chars (32 bytes), got {}",
            hex.len()
        )));
    }
    let mut out = [0u8; 32];
    let bytes = hex.as_bytes();
    for i in 0..32 {
        let hi = hex_nibble(bytes[2 * i])?;
        let lo = hex_nibble(bytes[2 * i + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, NetError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(NetError::Identity(format!(
            "invalid hex character '{}'",
            b as char
        ))),
    }
}

/// Verify an Ed25519 signature strictly against `public_key` and `message`.
pub fn verify_ed25519(public_key: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    let Ok(vk) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    let Ok(sig_bytes): Result<[u8; 64], _> = signature.try_into() else {
        return false;
    };
    let sig = Signature::from_bytes(&sig_bytes);
    vk.verify_strict(message, &sig).is_ok()
}

/// Build the canonical, unambiguous, domain-separated byte string covered by
/// [`SpaceState::signature`].
pub fn space_state_signing_bytes(state: &SpaceState) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128 + state.members.len() * 64);
    buf.extend_from_slice(SPACE_STATE_SIGN_DOMAIN);
    buf.extend_from_slice(state.space_id.as_bytes());
    let name_bytes = state.name.as_bytes();
    buf.extend_from_slice(&(name_bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(name_bytes);
    buf.extend_from_slice(state.owner_id.as_bytes());
    buf.extend_from_slice(&state.owner_signing_pub);
    buf.push(u8::from(state.allow_joins));
    buf.push(u8::from(state.has_password));
    buf.extend_from_slice(&state.version.to_le_bytes());
    buf.extend_from_slice(&(state.members.len() as u32).to_le_bytes());
    for m in &state.members {
        buf.extend_from_slice(m.host_id.as_bytes());
        let m_name = m.name.as_bytes();
        buf.extend_from_slice(&(m_name.len() as u32).to_le_bytes());
        buf.extend_from_slice(m_name);
        buf.push(match m.os {
            Os::Windows => 0,
            Os::MacOs => 1,
        });
        buf.extend_from_slice(&m.static_pub);
        buf.extend_from_slice(&m.added_at.to_le_bytes());
    }
    buf
}

/// Sign `state` in place using the Space owner's [`NodeIdentity`].
pub fn sign_space_state(state: &mut SpaceState, identity: &NodeIdentity) {
    state.owner_signing_pub = *identity.signing_public();
    let payload = space_state_signing_bytes(state);
    state.signature = identity.sign(&payload).to_vec();
}

/// Verify structural invariants and self-consistent Ed25519 signature of a [`SpaceState`]
/// (used at initial join time before pinning `owner_signing_pub`).
pub fn verify_space_state_self(state: &SpaceState) -> bool {
    if state.version == 0 || state.signature.len() != 64 {
        return false;
    }
    if state.owner_id.is_nil() || state.name.len() > MAX_NAME_LEN {
        return false;
    }
    if state.members.is_empty() || state.members.len() > MAX_SPACE_MEMBERS {
        return false;
    }
    // Owner must be present in members, and all host_ids / static_pubs must be unique & non-nil.
    let mut seen_ids = HashSet::with_capacity(state.members.len());
    let mut seen_keys = HashSet::with_capacity(state.members.len());
    let mut owner_present = false;
    for m in &state.members {
        if m.host_id.is_nil() || m.name.len() > MAX_NAME_LEN {
            return false;
        }
        if m.host_id == state.owner_id {
            owner_present = true;
        }
        if !seen_ids.insert(m.host_id) || !seen_keys.insert(m.static_pub) {
            return false;
        }
    }
    if !owner_present {
        return false;
    }
    let payload = space_state_signing_bytes(state);
    verify_ed25519(&state.owner_signing_pub, &payload, &state.signature)
}

/// Verify a [`SpaceState`] against the pinned `expected_space_id` and `pinned_owner_signing_pub`.
pub fn verify_space_state(
    state: &SpaceState,
    expected_space_id: Uuid,
    pinned_owner_signing_pub: &[u8; 32],
) -> bool {
    state.space_id == expected_space_id
        && state.owner_signing_pub == *pinned_owner_signing_pub
        && verify_space_state_self(state)
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Create and sign the initial version-1 [`SpaceState`] when the owner creates a new Space.
pub fn create_initial_space_state(
    owner_host: &HostInfo,
    space_name: String,
    has_password: bool,
    identity: &NodeIdentity,
) -> SpaceState {
    let safe_space_name = sanitize_name(&space_name, MAX_NAME_LEN, "Space");
    let safe_owner_name = sanitize_name(&owner_host.name, MAX_NAME_LEN, "Owner");
    let mut state = SpaceState {
        space_id: Uuid::new_v4(),
        name: safe_space_name,
        owner_id: owner_host.id,
        owner_signing_pub: *identity.signing_public(),
        allow_joins: true,
        has_password,
        members: vec![SpaceMember {
            host_id: owner_host.id,
            name: safe_owner_name,
            os: owner_host.os,
            static_pub: *identity.noise_public(),
            added_at: now_unix_secs(),
        }],
        version: 1,
        signature: Vec::new(),
    };
    sign_space_state(&mut state, identity);
    state
}

/// Returns `true` iff `(host_id, static_pub)` matches an authorized member in `state`.
pub fn space_state_has_member(
    state: &SpaceState,
    host_id: HostId,
    static_pub: &[u8; 32],
) -> bool {
    state
        .members
        .iter()
        .any(|m| m.host_id == host_id && m.static_pub == *static_pub)
}

/// Look up an authorized member by its 32-byte X25519 static public key.
pub fn space_state_member_by_key<'a>(
    state: &'a SpaceState,
    static_pub: &[u8; 32],
) -> Option<&'a SpaceMember> {
    state.members.iter().find(|m| m.static_pub == *static_pub)
}

/// Owner-only: admit a new computer (or refresh an existing static key's metadata), bump
/// `version`, and re-sign.
pub fn space_state_admit_member(
    current: &SpaceState,
    host: &HostInfo,
    static_pub: [u8; 32],
    identity: &NodeIdentity,
) -> Result<SpaceState, String> {
    if current.owner_signing_pub != *identity.signing_public() {
        return Err("only the Space owner can admit members".to_string());
    }
    if !current.allow_joins {
        return Err("joinsClosed".to_string());
    }
    if host.id.is_nil() {
        return Err("invalid nil host ID".to_string());
    }
    // Reject if a different static key tries to impersonate an existing member's HostId.
    if current
        .members
        .iter()
        .any(|m| m.host_id == host.id && m.static_pub != static_pub)
    {
        return Err("host ID already belongs to another member key".to_string());
    }

    let safe_name = sanitize_name(&host.name, MAX_NAME_LEN, "Peer");
    let mut next = current.clone();
    if let Some(existing) = next.members.iter_mut().find(|m| m.static_pub == static_pub) {
        if existing.host_id == current.owner_id && host.id != current.owner_id {
            return Err("cannot reassign the Space owner's host ID".to_string());
        }
        existing.host_id = host.id;
        existing.name = safe_name;
        existing.os = host.os;
    } else {
        if next.members.len() >= MAX_SPACE_MEMBERS {
            return Err(JOIN_REPLY_FULL.to_string());
        }
        next.members.push(SpaceMember {
            host_id: host.id,
            name: safe_name,
            os: host.os,
            static_pub,
            added_at: now_unix_secs(),
        });
    }
    next.version = next
        .version
        .checked_add(1)
        .ok_or_else(|| "SpaceState version overflow".to_string())?;
    sign_space_state(&mut next, identity);
    Ok(next)
}

/// Owner-only: remove a member by `host_id`, bump `version`, and re-sign.
pub fn space_state_remove_member(
    current: &SpaceState,
    host_id: HostId,
    identity: &NodeIdentity,
) -> Result<SpaceState, String> {
    if current.owner_signing_pub != *identity.signing_public() {
        return Err("only the Space owner can remove members".to_string());
    }
    if host_id == current.owner_id {
        return Err("the Space owner cannot be removed".to_string());
    }
    let before = current.members.len();
    let mut next = current.clone();
    next.members.retain(|m| m.host_id != host_id);
    if next.members.len() == before {
        return Err("member not found in Space".to_string());
    }
    next.allow_joins = false;
    next.version = next
        .version
        .checked_add(1)
        .ok_or_else(|| "SpaceState version overflow".to_string())?;
    sign_space_state(&mut next, identity);
    Ok(next)
}

/// Owner-only: toggle `allow_joins`, bump `version`, and re-sign.
pub fn space_state_set_allow_joins(
    current: &SpaceState,
    allow: bool,
    identity: &NodeIdentity,
) -> Result<SpaceState, String> {
    if current.owner_signing_pub != *identity.signing_public() {
        return Err("only the Space owner can change allow_joins".to_string());
    }
    let mut next = current.clone();
    next.allow_joins = allow;
    next.version = next
        .version
        .checked_add(1)
        .ok_or_else(|| "SpaceState version overflow".to_string())?;
    sign_space_state(&mut next, identity);
    Ok(next)
}

/// Owner-only: update `has_password`, bump `version`, and re-sign.
pub fn space_state_set_has_password(
    current: &SpaceState,
    has_password: bool,
    identity: &NodeIdentity,
) -> Result<SpaceState, String> {
    if current.owner_signing_pub != *identity.signing_public() {
        return Err("only the Space owner can change the password".to_string());
    }
    let mut next = current.clone();
    next.has_password = has_password;
    next.version = next
        .version
        .checked_add(1)
        .ok_or_else(|| "SpaceState version overflow".to_string())?;
    sign_space_state(&mut next, identity);
    Ok(next)
}

/// Live membership credentials and authoritative state held by [`crate::NetNode`].
#[derive(Clone)]
pub struct SpaceMembership {
    /// Owner-signed authoritative Space state.
    pub space_state: SpaceState,
    /// Persistent 32-byte Space member PSK (Mode `0x01`, survives join password/code changes).
    pub member_psk: [u8; 32],
    /// Current 32-byte Argon2id join PSK (Mode `0x02`). Owner always keeps this up to date;
    /// non-owner members keep the join PSK they joined with so they can authenticate joiners
    /// and report `NotOwner` when the owner is offline.
    pub join_psk: Option<[u8; 32]>,
    /// 16-char lowercase hex tag derived ONLY from the join code (not the password), advertised
    /// in mDNS TXT `join=` so joiners can locate Space peers without offline password leakage.
    pub join_code_tag_hex: Option<String>,
    /// Whether this local node is the Space owner.
    pub is_owner: bool,
}

impl Drop for SpaceMembership {
    fn drop(&mut self) {
        self.member_psk.zeroize();
        if let Some(ref mut jp) = self.join_psk {
            jp.zeroize();
        }
    }
}

impl std::fmt::Debug for SpaceMembership {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpaceMembership")
            .field("space_id", &self.space_state.space_id)
            .field("version", &self.space_state.version)
            .field("is_owner", &self.is_owner)
            .field("allow_joins", &self.space_state.allow_joins)
            .field("members", &self.space_state.members.len())
            .finish_non_exhaustive()
    }
}

impl SpaceMembership {
    /// 16-char lowercase hex mDNS tag derived from `space_id` so existing members always find
    /// each other even after join code/password changes.
    pub fn space_tag_hex(&self) -> String {
        compute_space_id_tag_hex(self.space_state.space_id)
    }
}

/// Configuration for per-IP authentication failure backoff.
#[derive(Debug, Clone, Copy)]
pub struct IpBackoffConfig {
    /// Sliding window over which failures are counted (default 60 s).
    pub window: Duration,
    /// Failure count within `window` that triggers backoff (default 5).
    pub threshold: usize,
    /// Initial backoff duration once `threshold` is hit (default 2 s; doubles on repeat).
    pub base_backoff: Duration,
    /// Maximum per-IP backoff cap (default 60 s).
    pub max_backoff: Duration,
}

impl Default for IpBackoffConfig {
    fn default() -> Self {
        Self {
            window: DEFAULT_IP_BACKOFF_WINDOW,
            threshold: DEFAULT_IP_BACKOFF_THRESHOLD,
            base_backoff: DEFAULT_IP_BACKOFF_BASE,
            max_backoff: DEFAULT_IP_BACKOFF_MAX,
        }
    }
}

struct IpRecord {
    failures: VecDeque<Instant>,
    blocked_until: Option<Instant>,
    backoff_level: u32,
    last_seen: Instant,
}

/// Per-IP brute-force rate limiter with per-IPv6 `/64` and global failed-join limits:
/// - Per-IP: enforces exponential backoff after `threshold` (default 5) failed handshakes per
///   `window` (default 1 minute) from the same IP address.
/// - Per-IPv6 `/64` join limit: stops IPv6 SLAAC IID rotation from bypassing join backoff without
///   blocking existing members' `CONN_MODE_MEMBER` reconnects on the same subnet.
/// - Global join limit: caps total failed joins across all source IPs with a short max cap (15 s)
///   so legitimate owner retries recover quickly.
pub struct IpBackoffTracker {
    config: IpBackoffConfig,
    entries: HashMap<IpAddr, IpRecord>,
    ipv6_prefix_joins: HashMap<u64, IpRecord>,
    global_joins: IpRecord,
}

impl IpRecord {
    fn new(now: Instant) -> Self {
        Self {
            failures: VecDeque::new(),
            blocked_until: None,
            backoff_level: 0,
            last_seen: now,
        }
    }

    fn check(&mut self, now: Instant) -> Result<(), Duration> {
        if let Some(until) = self.blocked_until {
            if now < until {
                return Err(until.saturating_duration_since(now));
            }
            self.blocked_until = None;
        }
        Ok(())
    }

    fn record_failure(
        &mut self,
        now: Instant,
        window: Duration,
        threshold: usize,
        base_backoff: Duration,
        max_backoff: Duration,
    ) -> Option<Duration> {
        self.last_seen = now;
        while let Some(&front) = self.failures.front() {
            if now.saturating_duration_since(front) > window {
                self.failures.pop_front();
            } else {
                break;
            }
        }
        self.failures.push_back(now);

        if self.failures.len() >= threshold {
            let mult = 1u32.checked_shl(self.backoff_level.min(10)).unwrap_or(1024);
            let dur = base_backoff.saturating_mul(mult).min(max_backoff);
            self.backoff_level = self.backoff_level.saturating_add(1);
            self.blocked_until = Some(now + dur);
            Some(dur)
        } else {
            None
        }
    }

    fn reset(&mut self) {
        self.failures.clear();
        self.blocked_until = None;
        self.backoff_level = 0;
    }
}

impl IpBackoffTracker {
    pub fn new(config: IpBackoffConfig) -> Self {
        Self {
            config,
            entries: HashMap::new(),
            ipv6_prefix_joins: HashMap::new(),
            global_joins: IpRecord::new(Instant::now()),
        }
    }

    /// Normalize IPv4-mapped IPv6 addresses (`::ffff:a.b.c.d`) to `IpAddr::V4` so an attacker
    /// cannot bypass IPv4 limits via dual-stack sockets.
    pub fn normalize_ip(ip: IpAddr) -> IpAddr {
        match ip {
            IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => IpAddr::V4(v4),
                None => IpAddr::V6(v6),
            },
            IpAddr::V4(v4) => IpAddr::V4(v4),
        }
    }

    /// Extract the `/64` network prefix for a native (non-IPv4-mapped) IPv6 address.
    fn ipv6_slash64_prefix(ip: IpAddr) -> Option<u64> {
        match Self::normalize_ip(ip) {
            IpAddr::V6(v6) => {
                let o = v6.octets();
                Some(u64::from_be_bytes([o[0], o[1], o[2], o[3], o[4], o[5], o[6], o[7]]))
            }
            IpAddr::V4(_) => None,
        }
    }

    /// Check whether `ip` is currently allowed to start an inbound handshake.
    /// Returns `Err(remaining)` if currently backed off.
    pub fn check(&mut self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let key = Self::normalize_ip(ip);
        if let Some(rec) = self.entries.get_mut(&key) {
            rec.check(now)?;
        }
        Ok(())
    }

    /// Check whether `ip` is currently allowed to attempt a `CONN_MODE_JOIN` handshake, enforcing
    /// per-IP, per-IPv6 `/64` prefix, and global join-failure limits.
    pub fn check_join(&mut self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let mut max_wait: Option<Duration> = None;
        if let Err(w) = self.check(ip, now) {
            max_wait = Some(w);
        }
        if let Some(prefix) = Self::ipv6_slash64_prefix(ip) {
            if let Some(rec) = self.ipv6_prefix_joins.get_mut(&prefix) {
                if let Err(w) = rec.check(now) {
                    max_wait = Some(max_wait.map_or(w, |cur| cur.max(w)));
                }
            }
        }
        if let Err(w) = self.global_joins.check(now) {
            max_wait = Some(max_wait.map_or(w, |cur| cur.max(w)));
        }
        match max_wait {
            Some(w) => Err(w),
            None => Ok(()),
        }
    }

    /// Admit one `CONN_MODE_JOIN` attempt from `ip`, or refuse it with the remaining wait.
    ///
    /// An admitted attempt is counted as a failure at once, before any handshake byte is
    /// exchanged; only an admission ([`Self::record_join_success`]) takes it back. Counting it
    /// when it ends is not enough: every connection opened before the first failure is recorded
    /// passes the check, so each expiry of the limit would let through as many guesses as there
    /// are handshake slots instead of one (SEAM-08-23). Returns the backoff this attempt engaged,
    /// if any; the attempt itself still goes ahead.
    pub fn begin_join(&mut self, ip: IpAddr, now: Instant) -> Result<Option<Duration>, Duration> {
        self.check_join(ip, now)?;
        Ok(self.record_join_failure(ip, now))
    }

    /// Record an authentication/handshake failure from `ip`. Returns `Some(backoff_duration)` when
    /// backoff is triggered/extended.
    pub fn record_failure(&mut self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let key = Self::normalize_ip(ip);
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_TRACKED_IPS {
            // Evict oldest entry to bound memory.
            if let Some(oldest_ip) = self
                .entries
                .iter()
                .min_by_key(|(_, rec)| rec.last_seen)
                .map(|(&k, _)| k)
            {
                self.entries.remove(&oldest_ip);
            }
        }

        let rec = self
            .entries
            .entry(key)
            .or_insert_with(|| IpRecord::new(now));
        rec.record_failure(
            now,
            self.config.window,
            self.config.threshold,
            self.config.base_backoff,
            self.config.max_backoff,
        )
    }

    /// Record a failed `CONN_MODE_JOIN` attempt from `ip`, updating per-IP, per-IPv6 `/64`, and
    /// global join failure counters.
    pub fn record_join_failure(&mut self, ip: IpAddr, now: Instant) -> Option<Duration> {
        let mut engaged = self.record_failure(ip, now);

        if let Some(prefix) = Self::ipv6_slash64_prefix(ip) {
            if !self.ipv6_prefix_joins.contains_key(&prefix)
                && self.ipv6_prefix_joins.len() >= MAX_TRACKED_IPS
            {
                if let Some(oldest) = self
                    .ipv6_prefix_joins
                    .iter()
                    .min_by_key(|(_, rec)| rec.last_seen)
                    .map(|(&k, _)| k)
                {
                    self.ipv6_prefix_joins.remove(&oldest);
                }
            }
            let prefix_max = self.config.max_backoff.min(MAX_JOIN_PREFIX_BACKOFF);
            let rec = self
                .ipv6_prefix_joins
                .entry(prefix)
                .or_insert_with(|| IpRecord::new(now));
            if let Some(dur) = rec.record_failure(
                now,
                self.config.window,
                self.config.threshold,
                self.config.base_backoff,
                prefix_max,
            ) {
                engaged = Some(engaged.map_or(dur, |cur| cur.max(dur)));
            }
        }

        let global_threshold = self
            .config
            .threshold
            .saturating_mul(JOIN_GLOBAL_THRESHOLD_MULT)
            .max(self.config.threshold);
        let global_max = self.config.max_backoff.min(MAX_JOIN_GLOBAL_BACKOFF);
        if let Some(dur) = self.global_joins.record_failure(
            now,
            self.config.window,
            global_threshold,
            self.config.base_backoff,
            global_max,
        ) {
            engaged = Some(engaged.map_or(dur, |cur| cur.max(dur)));
        }

        engaged
    }

    /// Clear failure history for `ip` after a fully authenticated connection succeeds.
    pub fn record_success(&mut self, ip: IpAddr) {
        let key = Self::normalize_ip(ip);
        self.entries.remove(&key);
    }

    /// Clear per-IP, per-IPv6 `/64`, and global join backoff after a legitimate join admission.
    pub fn record_join_success(&mut self, ip: IpAddr) {
        self.record_success(ip);
        if let Some(prefix) = Self::ipv6_slash64_prefix(ip) {
            self.ipv6_prefix_joins.remove(&prefix);
        }
        self.global_joins.reset();
    }
}

/// Successful result of a Mode-Join (`0x02`) admission handshake with the Space owner.
#[derive(Clone)]
pub struct JoinAccepted {
    /// Owner-signed `SpaceState` containing the newly admitted local member.
    pub space_state: SpaceState,
    /// Persistent 32-byte Space member PSK for ongoing Mode-Member `XXpsk3` connections.
    pub member_psk: [u8; 32],
    /// Socket address of the owner that admitted us (used for immediate member link dial).
    pub owner_addr: SocketAddr,
}

impl std::fmt::Debug for JoinAccepted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinAccepted")
            .field("space_id", &self.space_state.space_id)
            .field("version", &self.space_state.version)
            .field("owner_addr", &self.owner_addr)
            .field("member_psk", &"[REDACTED]")
            .finish()
    }
}

impl Drop for JoinAccepted {
    fn drop(&mut self) {
        self.member_psk.zeroize();
    }
}

/// Longest time to wait for a Space with the typed code to appear in mDNS.
pub const DEFAULT_JOIN_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(4);

/// Time allowed to open a TCP connection to one candidate, over all of its addresses.
const JOIN_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);

/// A candidate's next address is dialled as well once the previous one has not connected in this
/// time, so one dead address (another adapter, a stale IPv6 route) does not hold up the join.
const JOIN_CONNECT_STAGGER: Duration = Duration::from_millis(250);

/// Time allowed for SPAKE2, Noise and the join reply once a connection is open.
const JOIN_EXCHANGE_TIMEOUT: Duration = HANDSHAKE_TIMEOUT;

/// After a candidate turns the join down, other candidates are still accepted until the browse
/// has run for [`JOIN_MIN_LISTEN`] and [`JOIN_SETTLE`] has passed since that answer. mDNS is not
/// authenticated, so the first answer may come from a spoofer: the real owner answers the same
/// query, normally within some 150 ms, and must not be shut out by it (SEAM-08-08).
const JOIN_MIN_LISTEN: Duration = Duration::from_millis(500);
const JOIN_SETTLE: Duration = Duration::from_millis(300);

/// While no candidate has answered at all (connections fail or hang), the browse runs at least
/// this long: another address of the same computer may still be advertised.
const JOIN_MIN_LISTEN_UNANSWERED: Duration = Duration::from_millis(1500);

/// Once a candidate has answered and listening has ended, attempts still running get this long.
const JOIN_PENDING_GRACE: Duration = Duration::from_secs(1);

fn is_peer_closed_io(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::BrokenPipe
    ) || matches!(e.raw_os_error(), Some(10053 | 10054))
}

/// Why one join attempt against one candidate failed.
#[derive(Debug)]
enum AttemptError {
    /// A typed outcome: the peer rejected the handshake, or sent a reply.
    Join(JoinError),
    /// The peer accepted the TCP connection and closed it before sending one handshake byte. A
    /// Space owner does that while its limit on failed joins is active; a computer that is not
    /// the owner always does.
    ClosedEarly,
    /// No connection, or the exchange stalled or broke without an answer from the peer.
    Unreachable(String),
}

/// Attempt a single Mode-Join (`0x02`) SPAKE2 + Noise `XXpsk3` admission handshake against `addr`.
///
/// Maps malformed PAKE replies, post-PAKE fake-owner aborts, and post-Msg-3 responder closes /
/// decryption errors to [`JoinError::WrongCredentials`] so wrong code, wrong password, fake owner,
/// and malformed PAKE messages are completely indistinguishable.
pub async fn try_join_addr(
    addr: SocketAddr,
    local_host: HostInfo,
    identity: &NodeIdentity,
    join_psk: &[u8; 32],
) -> Result<JoinAccepted, JoinError> {
    let stream = match timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(JoinError::Other(format!("connect to {addr} failed: {e}"))),
        Err(_) => return Err(JoinError::Other(format!("connect to {addr} timed out"))),
    };
    join_over_stream(stream, addr, local_host, identity, join_psk)
        .await
        .map_err(|e| match e {
            AttemptError::Join(e) => e,
            // Closing before any SPAKE2 reply bytes arrive occurs BEFORE the responder runs PAKE
            // (e.g., a non-owner rejecting CONN_MODE_JOIN, join backoff drop, or a v7 owner).
            AttemptError::ClosedEarly => {
                JoinError::Other("peer closed before completing join handshake".to_string())
            }
            AttemptError::Unreachable(msg) => JoinError::Other(msg),
        })
}

/// Run the join handshake and read the owner's reply over an open connection to `addr`.
async fn join_over_stream(
    stream: TcpStream,
    addr: SocketAddr,
    local_host: HostInfo,
    identity: &NodeIdentity,
    join_psk: &[u8; 32],
) -> Result<JoinAccepted, AttemptError> {
    let wrong = || AttemptError::Join(JoinError::WrongCredentials);
    let other = |msg: &str| AttemptError::Join(JoinError::Other(msg.to_string()));

    let mut hs = match timeout(
        HANDSHAKE_TIMEOUT,
        noise_handshake_initiator(
            stream,
            CONN_MODE_JOIN,
            identity.noise_private(),
            join_psk,
        ),
    )
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(NetError::WrongSpaceCode(_))) => return Err(wrong()),
        Ok(Err(NetError::Io(ref e))) if is_peer_closed_io(e) => {
            return Err(AttemptError::ClosedEarly);
        }
        Ok(Err(e)) => return Err(AttemptError::Unreachable(e.to_string())),
        Err(_) => {
            return Err(AttemptError::Unreachable(
                "join handshake timed out".to_string(),
            ));
        }
    };

    let req = Message::JoinRequest {
        version: PROTOCOL_VERSION,
        host: local_host.clone(),
    };
    match timeout(HANDSHAKE_TIMEOUT, hs.writer.write_message(&req)).await {
        Ok(Ok(())) => {}
        Ok(Err(NetError::Io(ref e))) if is_peer_closed_io(e) => return Err(wrong()),
        Ok(Err(e)) => return Err(AttemptError::Unreachable(e.to_string())),
        Err(_) => return Err(AttemptError::Unreachable("join request timed out".to_string())),
    }

    // In Noise XXpsk3, the responder validates the PSK upon receiving Msg 3; if the PSK is wrong,
    // the responder closes the socket immediately, so the initiator observes EOF/reset/abort/crypto
    // failure when reading the first encrypted transport reply.
    let reply = match timeout(HANDSHAKE_TIMEOUT, hs.reader.read_message()).await {
        Ok(Ok(msg)) => msg,
        Ok(Err(NetError::Io(ref e))) if is_peer_closed_io(e) => return Err(wrong()),
        Ok(Err(NetError::Crypto(_) | NetError::WrongSpaceCode(_))) => return Err(wrong()),
        Ok(Err(e)) => return Err(AttemptError::Unreachable(e.to_string())),
        Err(_) => return Err(AttemptError::Unreachable("join reply timed out".to_string())),
    };
    hs.writer.shutdown().await;

    // From here on the peer has proved that it knows the join secret.
    match reply {
        Message::JoinReply(JoinReply::Accepted {
            space_state,
            member_psk,
        }) => {
            if !verify_space_state_self(&space_state) {
                return Err(other("invalid SpaceState signature from owner"));
            }
            if !space_state_has_member(&space_state, local_host.id, identity.noise_public()) {
                return Err(other("owner SpaceState does not contain our static key"));
            }
            // Verify that the responder's authenticated Noise static key matches the owner's
            // static key in the signed SpaceState!
            let owner_matches = space_state
                .members
                .iter()
                .any(|m| m.host_id == space_state.owner_id && m.static_pub == hs.remote_static_pub);
            if !owner_matches {
                return Err(other("responder static key does not match SpaceState owner"));
            }
            Ok(JoinAccepted {
                space_state,
                member_psk,
                owner_addr: addr,
            })
        }
        Message::JoinReply(JoinReply::JoinsClosed) => {
            Err(AttemptError::Join(JoinError::JoinsClosed))
        }
        Message::JoinReply(JoinReply::NotOwner) => Err(AttemptError::Join(JoinError::OwnerOffline)),
        Message::JoinReply(JoinReply::VersionMismatch { local: peer_version, .. }) => {
            Err(AttemptError::Join(JoinError::VersionMismatch {
                local: PROTOCOL_VERSION,
                remote: peer_version,
            }))
        }
        Message::JoinReply(JoinReply::Rejected(msg)) => Err(AttemptError::Join(match msg.as_str() {
            JOIN_REPLY_REMOVED => JoinError::Removed,
            JOIN_REPLY_FULL => JoinError::SpaceFull,
            _ => JoinError::Other(sanitize_name(
                &msg,
                160,
                "The space owner rejected this computer",
            )),
        })),
        _ => Err(other("unexpected reply during join")),
    }
}

/// Open a TCP connection to the first of `addrs` that answers. Addresses are tried in order; the
/// next one starts as soon as the previous one fails, or after [`JOIN_CONNECT_STAGGER`] without
/// an answer. Only connections race: the join handshake runs once, on the winner, so a wrong
/// password still costs the owner's rate limit a single failure.
async fn connect_first(addrs: &[SocketAddr]) -> Result<(TcpStream, SocketAddr), String> {
    let mut dials = tokio::task::JoinSet::new();
    let mut next = 0;
    let mut last_err = "no address to connect to".to_string();
    loop {
        if next < addrs.len() {
            let addr = addrs[next];
            next += 1;
            dials.spawn(async move { (addr, TcpStream::connect(addr).await) });
        }
        if dials.is_empty() {
            return Err(last_err);
        }
        tokio::select! {
            done = dials.join_next() => match done {
                Some(Ok((addr, Ok(stream)))) => return Ok((stream, addr)),
                Some(Ok((_, Err(e)))) => last_err = format!("connect failed: {e}"),
                Some(Err(_)) | None => {}
            },
            () = tokio::time::sleep(JOIN_CONNECT_STAGGER), if next < addrs.len() => {}
        }
    }
}

/// How one attempt ended, and on which address its handshake ran (if a connection opened).
struct AttemptOutcome {
    id: usize,
    connected: Option<SocketAddr>,
    result: Result<JoinAccepted, AttemptError>,
}

/// One join attempt against one candidate computer, reachable at any of `addrs`. Returns the
/// address the connection opened on, if any, with the result.
async fn attempt_candidate(
    addrs: Vec<SocketAddr>,
    local_host: HostInfo,
    identity: NodeIdentity,
    join_psk: Zeroizing<[u8; 32]>,
) -> (Option<SocketAddr>, Result<JoinAccepted, AttemptError>) {
    let (stream, addr) = match timeout(JOIN_CONNECT_TIMEOUT, connect_first(&addrs)).await {
        Ok(Ok(connected)) => connected,
        Ok(Err(e)) => return (None, Err(AttemptError::Unreachable(e))),
        Err(_) => {
            return (
                None,
                Err(AttemptError::Unreachable("connect timed out".to_string())),
            );
        }
    };
    let result = match timeout(
        JOIN_EXCHANGE_TIMEOUT,
        join_over_stream(stream, addr, local_host, &identity, &join_psk),
    )
    .await
    {
        Ok(res) => res,
        Err(_) => Err(AttemptError::Unreachable("join timed out".to_string())),
    };
    (Some(addr), result)
}

/// Discover candidate Space peers (via explicit `seed_addrs` and/or the code's mDNS tag),
/// attempt Mode-Join against them, and return either [`JoinAccepted`] or a typed [`JoinError`].
pub async fn join_space_discover_and_dial(
    local_host: HostInfo,
    identity: &NodeIdentity,
    secret: &SpaceSecret,
    seed_addrs: &[SocketAddr],
    enable_mdns: bool,
    discover_timeout: Duration,
) -> Result<JoinAccepted, JoinError> {
    let mut discovery = None;
    let mut disc_rx = None;
    if enable_mdns {
        let (disc_tx, rx) = mpsc::channel(64);
        match JoinDiscoveryHandle::start(
            local_host.id,
            &secret.code_tag_hex(),
            &secret.legacy_code_tag_hex(),
            disc_tx,
        ) {
            Ok(handle) => {
                discovery = Some(handle);
                disc_rx = Some(rx);
            }
            Err(_) if seed_addrs.is_empty() => {
                return Err(JoinError::Other(
                    "Can't search the local network. Check this computer's connection, or use Connect by IP."
                        .to_string(),
                ));
            }
            Err(_) => {}
        }
    }
    let res = join_space_with_candidates(
        local_host,
        identity,
        secret.psk(),
        seed_addrs,
        disc_rx,
        discover_timeout,
    )
    .await;
    drop(discovery);
    res
}

/// The join itself, with discovery handed in as a channel of candidates whose mDNS advertisement
/// carried the tag of the typed join code (`None` when there is no discovery).
///
/// Every candidate is dialled as soon as it is known, all at the same time. An admission returns
/// at once, and so does a reply that only someone holding the join secret can send (joins closed,
/// removed, full, version mismatch, any other rejection). Any other failure is remembered while
/// more candidates are accepted for a short, bounded time, and the most telling failure is
/// reported:
///
/// - a candidate advertising the code rejected the handshake: [`JoinError::WrongPassword`];
/// - a typed address rejected it: [`JoinError::WrongCredentials`];
/// - a candidate advertising the code closed before the handshake: [`JoinError::TooManyAttempts`];
/// - a typed address did that, or answered "not the owner": [`JoinError::OwnerOffline`];
/// - candidates were known but none could be connected to: [`JoinError::Unreachable`];
/// - nothing advertised the code and no address was given: [`JoinError::SpaceNotFound`].
#[doc(hidden)]
pub async fn join_space_with_candidates(
    local_host: HostInfo,
    identity: &NodeIdentity,
    join_psk: &[u8; 32],
    seed_addrs: &[SocketAddr],
    mut disc_rx: Option<mpsc::Receiver<crate::discovery::DiscoveredPeer>>,
    discover_timeout: Duration,
) -> Result<JoinAccepted, JoinError> {
    let start = Instant::now();
    let mut attempts: tokio::task::JoinSet<AttemptOutcome> = tokio::task::JoinSet::new();
    // Addresses of every attempt, indexed by attempt ID.
    let mut launched: Vec<Vec<SocketAddr>> = Vec::new();
    let mut running: HashSet<usize> = HashSet::new();
    // Address -> the attempt that is dialling it, or that found it unreachable.
    let mut tried: HashMap<SocketAddr, usize> = HashMap::new();
    // Addresses on which a computer answered the join (anything but "unreachable").
    let mut answered: HashSet<SocketAddr> = HashSet::new();
    // Advertisements that share an address with a running attempt, kept until it ends.
    let mut queued: HashMap<usize, Vec<Vec<SocketAddr>>> = HashMap::new();
    // Addresses handed to attempts so far, counted against MAX_JOIN_DIAL_ATTEMPTS.
    let mut dialled = 0usize;
    // Typed addresses are tried one after another: they may all be the same computer.
    let mut seeds: VecDeque<SocketAddr> = VecDeque::new();
    let mut seed_attempts: HashSet<usize> = HashSet::new();
    for &addr in seed_addrs {
        if !seeds.contains(&addr) {
            seeds.push_back(addr);
        }
    }

    let mut advertised: HashSet<SocketAddr> = HashSet::new();
    let mut rejected: HashSet<SocketAddr> = HashSet::new();
    let mut closed_early: HashSet<SocketAddr> = HashSet::new();
    let mut not_owner = false;
    let mut unreachable = false;
    let mut version_mismatch: Option<(u16, u16)> = None;
    let mut first_failure: Option<Instant> = None;
    // The first time a computer turned the join down, as opposed to not answering.
    let mut first_answer: Option<Instant> = None;

    // Start one attempt for the addresses of `addrs` that are neither being dialled nor known
    // to be unreachable. Returns its ID, or `None` when nothing is left to dial.
    let launch = |attempts: &mut tokio::task::JoinSet<AttemptOutcome>,
                  launched: &mut Vec<Vec<SocketAddr>>,
                  running: &mut HashSet<usize>,
                  tried: &mut HashMap<SocketAddr, usize>,
                  dialled: &mut usize,
                  addrs: &[SocketAddr]| {
        let room = MAX_JOIN_DIAL_ATTEMPTS.saturating_sub(*dialled);
        let mut fresh: Vec<SocketAddr> = Vec::new();
        for addr in addrs {
            if fresh.len() < room && !tried.contains_key(addr) && !fresh.contains(addr) {
                fresh.push(*addr);
            }
        }
        if fresh.is_empty() {
            return None;
        }
        let id = launched.len();
        for addr in &fresh {
            tried.insert(*addr, id);
        }
        *dialled += fresh.len();
        launched.push(fresh.clone());
        running.insert(id);
        let host = local_host.clone();
        let identity = identity.clone();
        let psk = Zeroizing::new(*join_psk);
        attempts.spawn(async move {
            let (connected, result) = attempt_candidate(fresh, host, identity, psk).await;
            AttemptOutcome {
                id,
                connected,
                result,
            }
        });
        Some(id)
    };

    if let Some(addr) = seeds.pop_front() {
        if let Some(id) = launch(
            &mut attempts,
            &mut launched,
            &mut running,
            &mut tried,
            &mut dialled,
            &[addr],
        ) {
            seed_attempts.insert(id);
        }
    }

    loop {
        let now = Instant::now();
        let listen_until = match (first_answer, first_failure) {
            (Some(answered_at), _) => (answered_at + JOIN_SETTLE)
                .max(start + JOIN_MIN_LISTEN)
                .min(start + discover_timeout),
            (None, Some(failed_at)) => (failed_at + JOIN_SETTLE)
                .max(start + JOIN_MIN_LISTEN_UNANSWERED)
                .min(start + discover_timeout),
            (None, None) => start + discover_timeout,
        };
        let listening =
            disc_rx.is_some() && now < listen_until && dialled < MAX_JOIN_DIAL_ATTEMPTS;
        if !listening && attempts.is_empty() {
            break;
        }
        // Every attempt is bounded by its own timeouts. Once a candidate has answered, the others
        // are not waited for that long, except typed addresses, which are tried in turn.
        let give_up_at = if listening {
            listen_until
        } else if answered.is_empty() || running.iter().any(|id| seed_attempts.contains(id)) {
            now + JOIN_CONNECT_TIMEOUT + JOIN_EXCHANGE_TIMEOUT
        } else {
            listen_until.max(first_failure.unwrap_or(now)) + JOIN_PENDING_GRACE
        };
        if !listening && now >= give_up_at {
            break;
        }

        tokio::select! {
            peer = async {
                match disc_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => None,
                }
            }, if listening => {
                let Some(peer) = peer else {
                    disc_rx = None;
                    continue;
                };
                if peer.version != 0 && peer.version != PROTOCOL_VERSION {
                    version_mismatch = Some((PROTOCOL_VERSION, peer.version));
                    first_failure.get_or_insert_with(Instant::now);
                    first_answer.get_or_insert_with(Instant::now);
                    continue;
                }
                let addrs: Vec<SocketAddr> = peer
                    .addrs
                    .into_iter()
                    .filter(|addr| crate::discovery::is_dialable_peer_addr(*addr))
                    .collect();
                advertised.extend(addrs.iter().copied());
                if addrs.iter().any(|addr| answered.contains(addr)) {
                    // The computer at one of these addresses has already answered. A second
                    // handshake would only spend another failure of its rate limit.
                    continue;
                }
                let in_flight = addrs
                    .iter()
                    .filter_map(|addr| tried.get(addr).copied())
                    .find(|id| running.contains(id));
                match in_flight {
                    // Probably the same computer as that attempt. Decide when it has ended.
                    Some(id) => queued.entry(id).or_default().push(addrs),
                    None => {
                        launch(
                            &mut attempts,
                            &mut launched,
                            &mut running,
                            &mut tried,
                            &mut dialled,
                            &addrs,
                        );
                    }
                }
            }
            done = attempts.join_next(), if !attempts.is_empty() => {
                let Some(Ok(AttemptOutcome { id, connected, result })) = done else {
                    continue;
                };
                running.remove(&id);
                let is_seed = seed_attempts.contains(&id);
                let mut try_next_seed = false;
                let mut got_answer = true;
                match result {
                    Ok(accepted) => return Ok(accepted),
                    // Encrypted replies: the sender holds the join secret, so it is the owner
                    // and its answer is final.
                    Err(AttemptError::Join(
                        definite @ (JoinError::JoinsClosed
                        | JoinError::Removed
                        | JoinError::SpaceFull
                        | JoinError::VersionMismatch { .. }
                        | JoinError::Other(_)),
                    )) => return Err(definite),
                    Err(AttemptError::Join(JoinError::OwnerOffline)) => {
                        not_owner = true;
                        try_next_seed = is_seed;
                    }
                    Err(AttemptError::Join(_)) => {
                        // Never stop at the first rejection: mDNS `role=owner` is not
                        // authenticated, so a LAN spoofer can answer first. Other candidates
                        // stay in play until the listening window closes (SEAM-08-08).
                        rejected.extend(connected);
                    }
                    Err(AttemptError::ClosedEarly) => {
                        closed_early.extend(connected);
                        try_next_seed = is_seed;
                    }
                    Err(AttemptError::Unreachable(_)) => {
                        unreachable = true;
                        got_answer = false;
                        try_next_seed = is_seed;
                    }
                }
                first_failure.get_or_insert_with(Instant::now);
                if got_answer {
                    first_answer.get_or_insert_with(Instant::now);
                    // Only the address that answered is settled. The other addresses of this
                    // attempt were merely listed next to it, by an advertisement nobody has
                    // authenticated: they stay open for a candidate that lists them without it.
                    for addr in &launched[id] {
                        if tried.get(addr) == Some(&id) {
                            tried.remove(addr);
                        }
                    }
                    answered.extend(connected);
                }
                for addrs in queued.remove(&id).unwrap_or_default() {
                    if addrs.iter().any(|addr| answered.contains(addr)) {
                        continue;
                    }
                    launch(
                        &mut attempts,
                        &mut launched,
                        &mut running,
                        &mut tried,
                        &mut dialled,
                        &addrs,
                    );
                }
                if try_next_seed {
                    while let Some(addr) = seeds.pop_front() {
                        if answered.contains(&addr) {
                            continue;
                        }
                        if let Some(next) = launch(
                            &mut attempts,
                            &mut launched,
                            &mut running,
                            &mut tried,
                            &mut dialled,
                            &[addr],
                        ) {
                            seed_attempts.insert(next);
                            break;
                        }
                    }
                }
            }
            () = tokio::time::sleep_until(tokio::time::Instant::from_std(give_up_at)) => {}
        }
    }

    // The mDNS tag is derived from the code alone, and anyone on the network can read it. So "a
    // computer advertising this code rejected us" already tells the joiner that the password is
    // the wrong part, without the owner sending anything more than it did before.
    let seen = |set: &HashSet<SocketAddr>| set.iter().any(|addr| advertised.contains(addr));
    Err(if let Some((local, remote)) = version_mismatch {
        JoinError::VersionMismatch { local, remote }
    } else if seen(&rejected) {
        JoinError::WrongPassword
    } else if !rejected.is_empty() {
        JoinError::WrongCredentials
    } else if seen(&closed_early) {
        JoinError::TooManyAttempts
    } else if not_owner || !closed_early.is_empty() {
        JoinError::OwnerOffline
    } else if unreachable {
        JoinError::Unreachable
    } else {
        JoinError::SpaceNotFound
    })
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[tokio::test]
    async fn joining_protocol_five_peer_reports_both_versions() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let psk = [7; 32];
        let peer = tokio::spawn(async move {
            let identity = NodeIdentity::generate();
            let (stream, _) = listener.accept().await.unwrap();
            let mut hs = crate::transport::noise_handshake_responder(
                stream, identity.noise_private(), |_| Ok(psk),
            ).await.unwrap();
            assert!(matches!(hs.reader.read_message().await.unwrap(), Message::JoinRequest { version: PROTOCOL_VERSION, .. }));
            hs.writer.write_message(&Message::JoinReply(JoinReply::VersionMismatch {
                local: 5, remote: PROTOCOL_VERSION,
            })).await.unwrap();
        });
        let host = sample_host(1, "Current", Os::Windows);
        let error = try_join_addr(addr, host, &NodeIdentity::generate(), &psk).await.unwrap_err();
        peer.await.unwrap();
        assert_eq!(error, JoinError::VersionMismatch { local: PROTOCOL_VERSION, remote: 5 });
        assert!(error.user_message().contains("update Seam on all computers"));
    }

    fn sample_host(n: u128, name: &str, os: Os) -> HostInfo {
        HostInfo {
            id: Uuid::from_u128(n),
            name: name.to_string(),
            os,
            displays: Vec::new(),
        }
    }

    #[test]
    fn identity_persists_reloads_and_sets_restrictive_permissions() {
        let dir = std::env::temp_dir().join(format!("seam-id-test-{}", Uuid::new_v4()));
        let id1 = NodeIdentity::load_or_create(&dir).unwrap();
        let id2 = NodeIdentity::load_or_create(&dir).unwrap();
        assert_eq!(id1.noise_public(), id2.noise_public());
        assert_eq!(id1.signing_public(), id2.signing_public());

        let sig = id1.sign(b"hello seam");
        assert!(verify_ed25519(id2.signing_public(), b"hello seam", &sig));
        assert!(!verify_ed25519(id2.signing_public(), b"tampered", &sig));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = fs::metadata(NodeIdentity::file_path(&dir)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn space_state_signing_and_tamper_rejection() {
        let owner_id = NodeIdentity::generate();
        let member_id = NodeIdentity::generate();
        let attacker_id = NodeIdentity::generate();
        let owner = sample_host(1, "OwnerPC", Os::Windows);
        let member = sample_host(2, "MacBook", Os::MacOs);

        let st1 = create_initial_space_state(&owner, "Desk".into(), true, &owner_id);
        assert!(verify_space_state(
            &st1,
            st1.space_id,
            owner_id.signing_public()
        ));
        assert!(space_state_has_member(&st1, owner.id, owner_id.noise_public()));

        let st2 = space_state_admit_member(&st1, &member, *member_id.noise_public(), &owner_id)
            .unwrap();
        assert_eq!(st2.version, 2);
        assert!(verify_space_state(
            &st2,
            st1.space_id,
            owner_id.signing_public()
        ));
        assert!(space_state_has_member(
            &st2,
            member.id,
            member_id.noise_public()
        ));

        // Tamper with EVERY field and confirm rejection!
        let mut t = st2.clone();
        t.allow_joins = false;
        assert!(!verify_space_state(&t, st1.space_id, owner_id.signing_public()));

        let mut t = st2.clone();
        t.has_password = false;
        assert!(!verify_space_state(&t, st1.space_id, owner_id.signing_public()));

        let mut t = st2.clone();
        t.name = "Evil".into();
        assert!(!verify_space_state(&t, st1.space_id, owner_id.signing_public()));

        let mut t = st2.clone();
        t.version += 1;
        assert!(!verify_space_state(&t, st1.space_id, owner_id.signing_public()));

        let mut t = st2.clone();
        t.members[1].static_pub[0] ^= 0xFF;
        assert!(!verify_space_state(&t, st1.space_id, owner_id.signing_public()));

        let mut t = st2.clone();
        t.signature[0] ^= 0x01;
        assert!(!verify_space_state(&t, st1.space_id, owner_id.signing_public()));

        // Forged re-sign by an attacker key is rejected by pinned owner key check!
        let mut forged = st2.clone();
        sign_space_state(&mut forged, &attacker_id);
        assert!(verify_space_state_self(&forged));
        assert!(!verify_space_state(
            &forged,
            st1.space_id,
            owner_id.signing_public()
        ));

        // Non-owner cannot mutate.
        assert!(space_state_remove_member(&st2, member.id, &attacker_id).is_err());
        assert!(space_state_remove_member(&st2, owner.id, &owner_id).is_err());

        let st3 = space_state_remove_member(&st2, member.id, &owner_id).unwrap();
        assert_eq!(st3.version, 3);
        assert!(verify_space_state(
            &st3,
            st1.space_id,
            owner_id.signing_public()
        ));
        assert!(!space_state_has_member(
            &st3,
            member.id,
            member_id.noise_public()
        ));
    }

    #[test]
    fn ip_backoff_triggers_after_5_failures_and_normalizes_ipv6_mapped() {
        let cfg = IpBackoffConfig {
            window: Duration::from_secs(60),
            threshold: 5,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(16),
        };
        let mut tracker = IpBackoffTracker::new(cfg);
        let ip_v4 = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50));
        let ip_v6_mapped = IpAddr::V6(Ipv4Addr::new(192, 168, 1, 50).to_ipv6_mapped());
        let other_ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 51));
        let t0 = Instant::now();

        for i in 0..4 {
            assert!(tracker.check(ip_v4, t0 + Duration::from_secs(i)).is_ok());
            assert!(tracker
                .record_failure(ip_v4, t0 + Duration::from_secs(i))
                .is_none());
        }
        // 5th failure (even arriving via ::ffff:192.168.1.50!) triggers 2s backoff.
        let b1 = tracker
            .record_failure(ip_v6_mapped, t0 + Duration::from_secs(4))
            .expect("5th failure must trigger backoff");
        assert_eq!(b1, Duration::from_secs(2));
        assert!(tracker.check(ip_v4, t0 + Duration::from_secs(5)).is_err());
        assert!(tracker
            .check(ip_v6_mapped, t0 + Duration::from_secs(5))
            .is_err());
        // Other IP is unaffected.
        assert!(tracker
            .check(other_ip, t0 + Duration::from_secs(5))
            .is_ok());

        // After 2s backoff expires, next check passes; another failure doubles to 4s.
        assert!(tracker.check(ip_v4, t0 + Duration::from_secs(7)).is_ok());
        let b2 = tracker
            .record_failure(ip_v4, t0 + Duration::from_secs(7))
            .expect("6th failure must double backoff");
        assert_eq!(b2, Duration::from_secs(4));

        // Plain IPv6 stays distinct.
        let plain_v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert!(tracker.check(plain_v6, t0 + Duration::from_secs(8)).is_ok());

        // Success resets tracker for that IP.
        tracker.record_success(ip_v4);
        assert!(tracker.check(ip_v4, t0 + Duration::from_secs(8)).is_ok());
    }

    #[test]
    fn ipv6_slash64_rotation_triggers_join_backoff_without_blocking_member_reconnects() {
        let cfg = IpBackoffConfig {
            window: Duration::from_secs(60),
            threshold: 5,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(60),
        };
        let mut tracker = IpBackoffTracker::new(cfg);
        let t0 = Instant::now();

        // Rotate 5 distinct IPv6 SLAAC IIDs inside the same /64 prefix.
        for i in 1..=4u16 {
            let ip: IpAddr = format!("2001:db8:abcd:1234::{i:x}").parse().unwrap();
            assert!(tracker.check_join(ip, t0).is_ok());
            assert!(tracker.record_join_failure(ip, t0).is_none());
        }
        let fifth: IpAddr = "2001:db8:abcd:1234::5".parse().unwrap();
        let dur = tracker
            .record_join_failure(fifth, t0)
            .expect("5th failure across /64 must trigger prefix join backoff");
        assert_eq!(dur, Duration::from_secs(2));

        // A brand-new IID in the same /64 is blocked for joins...
        let fresh_same_prefix: IpAddr = "2001:db8:abcd:1234::beef".parse().unwrap();
        assert!(tracker.check_join(fresh_same_prefix, t0 + Duration::from_secs(1)).is_err());
        // ...but existing member reconnects (check) on that /64 are NOT blocked!
        assert!(tracker.check(fresh_same_prefix, t0 + Duration::from_secs(1)).is_ok());

        // A different /64 is unaffected until global threshold is reached.
        let other_prefix: IpAddr = "2001:db8:abcd:5678::1".parse().unwrap();
        assert!(tracker.check_join(other_prefix, t0 + Duration::from_secs(1)).is_ok());

        // After the 2s backoff expires, a legitimate join succeeds and resets prefix backoff.
        assert!(tracker.check_join(fresh_same_prefix, t0 + Duration::from_secs(3)).is_ok());
        tracker.record_join_success(fresh_same_prefix);
        assert!(tracker.check_join(fresh_same_prefix, t0 + Duration::from_secs(3)).is_ok());
    }

    #[test]
    fn global_join_backoff_throttles_distributed_failures_and_caps_lockout() {
        let cfg = IpBackoffConfig {
            window: Duration::from_secs(60),
            threshold: 5,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(60),
        };
        let mut tracker = IpBackoffTracker::new(cfg);
        let t0 = Instant::now();

        // 14 failures from 14 distinct IPv4 addresses: below global threshold (15).
        for i in 1..=14u8 {
            let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, i));
            assert!(tracker.record_join_failure(ip, t0).is_none());
        }
        // 15th failure from a 15th IP engages global join backoff (2s).
        let dur1 = tracker
            .record_join_failure(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 15)), t0)
            .expect("15th distributed join failure must engage global backoff");
        assert_eq!(dur1, Duration::from_secs(2));

        // Any brand-new IP is blocked for joins while backoff is active, but not for member links.
        let new_ip = IpAddr::V4(Ipv4Addr::new(10, 0, 1, 99));
        assert!(tracker.check_join(new_ip, t0 + Duration::from_secs(1)).is_err());
        assert!(tracker.check(new_ip, t0 + Duration::from_secs(1)).is_ok());

        // Even under sustained distributed failures, global lockout stays capped at <= 15s
        // so the legitimate owner is not locked out for long.
        let mut t = t0 + Duration::from_secs(3);
        let mut max_seen = Duration::ZERO;
        for i in 16..=30u8 {
            let ip = IpAddr::V4(Ipv4Addr::new(10, 0, 0, i));
            if let Some(d) = tracker.record_join_failure(ip, t) {
                max_seen = max_seen.max(d);
            }
            t += Duration::from_secs(1);
        }
        assert!(
            max_seen <= MAX_JOIN_GLOBAL_BACKOFF,
            "global join backoff {max_seen:?} must stay capped at {MAX_JOIN_GLOBAL_BACKOFF:?}"
        );
    }

    /// SEAM-08-23: when the limit expires, attempts that start together must not all get a guess.
    #[test]
    fn join_attempts_started_together_get_one_guess_when_the_limit_expires() {
        let mut tracker = IpBackoffTracker::new(IpBackoffConfig::default());
        let t0 = Instant::now();
        let source = |n: u32| IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + n));

        // Sources that never repeat fill the global limit.
        let mut n = 0u32;
        let wait = loop {
            n += 1;
            match tracker.begin_join(source(n), t0) {
                Ok(_) => assert!(n < 100, "the global join limit never engaged"),
                Err(wait) => break wait,
            }
        };

        // The old order (check at the start, count at the end) lets every attempt that is
        // already in flight through: each of these eight checks passes.
        let expiry = t0 + wait;
        for i in 0..8 {
            assert!(tracker.check_join(source(1_000 + i), expiry).is_ok());
        }

        // Counted when admitted, only the first of eight simultaneous attempts gets a guess.
        let admitted = (0..8)
            .filter(|i| tracker.begin_join(source(2_000 + i), expiry).is_ok())
            .count();
        assert_eq!(admitted, 1);

        // An admission still clears the limit for the next legitimate computer.
        tracker.record_join_success(source(2_000));
        assert!(tracker.begin_join(source(3_000), expiry).is_ok());
    }

    /// SEAM-08-23: the ceiling on online guesses of the join secret, with default settings,
    /// against an attacker that never repeats a source address and retries every 10 ms.
    #[test]
    fn join_guesses_per_hour_are_bounded_for_rotating_sources() {
        let mut tracker = IpBackoffTracker::new(IpBackoffConfig::default());
        let t0 = Instant::now();
        let mut guesses = 0u32;
        for step in 0..360_000u32 {
            let now = t0 + Duration::from_millis(u64::from(step) * 10);
            if tracker
                .begin_join(IpAddr::V4(Ipv4Addr::from(0x0a00_0000 + step)), now)
                .is_ok()
            {
                guesses += 1;
            }
        }
        // The global window admits about 15 attempts a minute. This is the figure the audit
        // quotes for online password guessing; a change that raises it must be deliberate.
        assert!(
            (300..=1_000).contains(&guesses),
            "{guesses} join guesses in one hour"
        );
    }

    #[tokio::test]
    async fn spoofed_mdns_owner_does_not_abort_join() {
        let good_secret =
            SpaceSecret::from_code_and_password("SP00F-0WN3R", Some("right-pass")).unwrap();
        let fake_secret =
            SpaceSecret::from_code_and_password("SP00F-0WN3R", Some("wrong-pass")).unwrap();

        let owner_host = sample_host(10, "RealOwner", Os::Windows);
        let fake_host = sample_host(11, "FakeOwner", Os::MacOs);
        let joiner_host = sample_host(12, "Joiner", Os::MacOs);
        let owner_id = NodeIdentity::generate();
        let fake_id = NodeIdentity::generate();
        let joiner_id = NodeIdentity::generate();

        // Start a fake owner that runs Noise XXpsk3 with a different PSK (so it sends msg2 and
        // rejects msg3 -> initiator observes WrongCredentials).
        let fake_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_addr = fake_listener.local_addr().unwrap();
        let fake_psk = *fake_secret.psk();
        let fake_task = tokio::spawn(async move {
            if let Ok((stream, _)) = fake_listener.accept().await {
                let _ = crate::transport::noise_handshake_responder(
                    stream,
                    fake_id.noise_private(),
                    |_| Ok(fake_psk),
                )
                .await;
            }
        });

        // Start a real owner responder that accepts the join and returns a valid signed SpaceState.
        let real_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let real_addr = real_listener.local_addr().unwrap();
        let real_psk = *good_secret.psk();
        let member_psk = generate_member_psk();
        let owner_host_clone = owner_host.clone();
        let owner_id_clone = owner_id.clone();
        let real_task = tokio::spawn(async move {
            let (stream, _) = real_listener.accept().await.unwrap();
            let mut hs = crate::transport::noise_handshake_responder(
                stream,
                owner_id_clone.noise_private(),
                |_| Ok(real_psk),
            )
            .await
            .unwrap();
            let req = hs.reader.read_message().await.unwrap();
            let Message::JoinRequest { host, .. } = req else {
                panic!("expected JoinRequest");
            };
            let st0 = create_initial_space_state(
                &owner_host_clone,
                "TestSpace".into(),
                true,
                &owner_id_clone,
            );
            let st1 =
                space_state_admit_member(&st0, &host, hs.remote_static_pub, &owner_id_clone)
                    .unwrap();
            hs.writer
                .write_message(&Message::JoinReply(JoinReply::Accepted {
                    space_state: st1,
                    member_psk,
                }))
                .await
                .unwrap();
        });

        // Feed the spoofed `role=owner` candidate FIRST. The real owner is only heard of well
        // after the spoofer has rejected the join.
        let (disc_tx, disc_rx) = mpsc::channel(8);
        disc_tx
            .send(crate::discovery::DiscoveredPeer {
                host_id: fake_host.id,
                name: fake_host.name.clone(),
                os: Some(Os::MacOs),
                version: PROTOCOL_VERSION,
                is_owner: true,
                addrs: vec![fake_addr],
            })
            .await
            .unwrap();
        let real_peer = crate::discovery::DiscoveredPeer {
            host_id: owner_host.id,
            name: owner_host.name.clone(),
            os: Some(Os::Windows),
            version: PROTOCOL_VERSION,
            is_owner: true,
            addrs: vec![real_addr],
        };
        let feeder = tokio::spawn(async move {
            let _ = fake_task.await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = disc_tx.send(real_peer).await;
            // Keep the browse open, as a live mDNS browse would be.
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(disc_tx);
        });

        let accepted = join_space_with_candidates(
            joiner_host.clone(),
            &joiner_id,
            good_secret.psk(),
            &[],
            Some(disc_rx),
            DEFAULT_JOIN_DISCOVERY_TIMEOUT,
        )
        .await
        .expect("join must continue past the spoofed role=owner to the real owner");
        assert_eq!(accepted.owner_addr, real_addr);
        assert!(space_state_has_member(
            &accepted.space_state,
            joiner_host.id,
            joiner_id.noise_public()
        ));

        feeder.abort();
        real_task.await.unwrap();
    }

    /// A listener that completes the owner side of the handshake with `psk` and then answers
    /// every join with `reply`.
    async fn spawn_replying_owner(psk: [u8; 32], reply: JoinReply) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let owner_id = NodeIdentity::generate();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let Ok(mut hs) = crate::transport::noise_handshake_responder(
                    stream,
                    owner_id.noise_private(),
                    |_| Ok(psk),
                )
                .await
                else {
                    continue;
                };
                let _ = hs.reader.read_message().await;
                let _ = hs.writer.write_message(&Message::JoinReply(reply.clone())).await;
                hs.writer.shutdown().await;
            }
        });
        addr
    }

    /// The reply texts travel inside `JoinReply::Rejected`, which the joiner cuts to 160 bytes
    /// and strips of control characters. They must pass through unchanged.
    #[test]
    fn fixed_rejection_texts_survive_the_joiners_sanitizing() {
        for text in [JOIN_REPLY_REMOVED, JOIN_REPLY_FULL] {
            assert!(text.len() <= 160, "{} bytes", text.len());
            assert_eq!(sanitize_name(text, 160, "fallback"), text);
        }
    }

    /// Every encrypted answer of the owner is final: it is reported with its own reason and at
    /// once, without waiting for more advertisements.
    #[tokio::test]
    async fn the_owners_encrypted_answers_are_reported_at_once_with_their_reason() {
        let secret = SpaceSecret::from_code_and_password("R3PLY-T3XT5", Some("pw")).unwrap();
        let cases = [
            (JoinReply::JoinsClosed, JoinError::JoinsClosed),
            (JoinReply::Rejected(JOIN_REPLY_REMOVED.to_string()), JoinError::Removed),
            (JoinReply::Rejected(JOIN_REPLY_FULL.to_string()), JoinError::SpaceFull),
            (
                JoinReply::VersionMismatch { local: PROTOCOL_VERSION + 1, remote: PROTOCOL_VERSION },
                JoinError::VersionMismatch { local: PROTOCOL_VERSION, remote: PROTOCOL_VERSION + 1 },
            ),
            // What a 0.8.2 owner says when it is full: shown as it is.
            (
                JoinReply::Rejected("Space member limit (64) reached".to_string()),
                JoinError::Other("Space member limit (64) reached".to_string()),
            ),
        ];
        for (reply, expected) in cases {
            let addr = spawn_replying_owner(*secret.psk(), reply).await;
            let (disc_tx, disc_rx) = mpsc::channel(8);
            disc_tx.send(advert(1, vec![addr])).await.unwrap();
            let started = Instant::now();
            let err = join_space_with_candidates(
                sample_host(61, "Joiner", Os::MacOs),
                &NodeIdentity::generate(),
                secret.psk(),
                &[],
                Some(disc_rx),
                DEFAULT_JOIN_DISCOVERY_TIMEOUT,
            )
            .await
            .unwrap_err();
            assert_eq!(err, expected);
            assert!(
                started.elapsed() < Duration::from_millis(300),
                "{expected:?} took {:?}",
                started.elapsed()
            );
            drop(disc_tx);
        }
    }

    fn advert(n: u128, addrs: Vec<SocketAddr>) -> crate::discovery::DiscoveredPeer {
        crate::discovery::DiscoveredPeer {
            host_id: Uuid::from_u128(n),
            name: "Advertised".to_string(),
            os: Some(Os::Windows),
            version: PROTOCOL_VERSION,
            is_owner: true,
            addrs,
        }
    }

    /// A listener that runs the owner side of the join handshake with `psk` on every connection
    /// and counts them. It admits whoever gets through.
    async fn spawn_owner(
        psk: [u8; 32],
    ) -> (SocketAddr, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = std::sync::Arc::clone(&connections);
        let owner_id = NodeIdentity::generate();
        let owner_host = sample_host(900, "Owner", Os::Windows);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                counter.fetch_add(1, Ordering::SeqCst);
                let Ok(mut hs) = crate::transport::noise_handshake_responder(
                    stream,
                    owner_id.noise_private(),
                    |_| Ok(psk),
                )
                .await
                else {
                    continue;
                };
                let Ok(Message::JoinRequest { host, .. }) = hs.reader.read_message().await else {
                    continue;
                };
                let st0 = create_initial_space_state(&owner_host, "Space".into(), true, &owner_id);
                let st1 =
                    space_state_admit_member(&st0, &host, hs.remote_static_pub, &owner_id).unwrap();
                let _ = hs
                    .writer
                    .write_message(&Message::JoinReply(JoinReply::Accepted {
                        space_state: st1,
                        member_psk: [9; 32],
                    }))
                    .await;
            }
        });
        (addr, connections)
    }

    /// SEAM-08-08: a spoofed advertisement that lists the real owner's address next to its own
    /// must not make the joiner treat the owner's address as already answered.
    #[tokio::test]
    async fn spoofed_advert_listing_the_owners_address_does_not_shut_the_owner_out() {
        let good = SpaceSecret::from_code_and_password("SP00F-L1ST5", Some("right-pass")).unwrap();
        let (real_addr, _) = spawn_owner(*good.psk()).await;
        let (fake_addr, _) = spawn_owner([0x5A; 32]).await;

        let (disc_tx, disc_rx) = mpsc::channel(8);
        disc_tx.send(advert(1, vec![fake_addr, real_addr])).await.unwrap();
        let real = advert(2, vec![real_addr]);
        let feeder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = disc_tx.send(real).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(disc_tx);
        });

        let accepted = join_space_with_candidates(
            sample_host(60, "Joiner", Os::MacOs),
            &NodeIdentity::generate(),
            good.psk(),
            &[],
            Some(disc_rx),
            DEFAULT_JOIN_DISCOVERY_TIMEOUT,
        )
        .await
        .expect("the real owner must still be dialled");
        assert_eq!(accepted.owner_addr, real_addr);
        feeder.abort();
    }

    /// One wrong password must cost the owner's rate limit one failure, however many times and
    /// with however many addresses mDNS reports that computer.
    #[tokio::test]
    async fn a_computer_advertised_twice_gets_one_handshake() {
        let good = SpaceSecret::from_code_and_password("TW1CE-ADV3R", Some("right-pass")).unwrap();
        let bad = SpaceSecret::from_code_and_password("TW1CE-ADV3R", Some("wrong-pass")).unwrap();
        let (owner_addr, connections) = spawn_owner(*good.psk()).await;
        let dead = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();

        let (disc_tx, disc_rx) = mpsc::channel(8);
        disc_tx.send(advert(1, vec![owner_addr])).await.unwrap();
        let again = advert(1, vec![owner_addr, dead]);
        let feeder = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = disc_tx.send(again).await;
            tokio::time::sleep(Duration::from_secs(10)).await;
            drop(disc_tx);
        });

        let started = Instant::now();
        let err = join_space_with_candidates(
            sample_host(61, "Joiner", Os::MacOs),
            &NodeIdentity::generate(),
            bad.psk(),
            &[],
            Some(disc_rx),
            DEFAULT_JOIN_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();
        feeder.abort();
        assert_eq!(err, JoinError::WrongPassword);
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
        assert_eq!(connections.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn wrong_credentials_reported_when_no_owner_candidate_accepts() {
        let good_secret =
            SpaceSecret::from_code_and_password("WR0NG-CR3D1", Some("right-pass")).unwrap();
        let bad_secret =
            SpaceSecret::from_code_and_password("WR0NG-CR3D1", Some("wrong-pass")).unwrap();

        let owner_host = sample_host(20, "RealOwner", Os::Windows);
        let joiner_host = sample_host(21, "Joiner", Os::MacOs);
        let owner_id = NodeIdentity::generate();
        let joiner_id = NodeIdentity::generate();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let real_psk = *good_secret.psk();
        let owner_task = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let _ = crate::transport::noise_handshake_responder(
                    stream,
                    owner_id.noise_private(),
                    |_| Ok(real_psk),
                )
                .await;
            }
        });

        let (disc_tx, disc_rx) = mpsc::channel(4);
        disc_tx
            .send(crate::discovery::DiscoveredPeer {
                host_id: owner_host.id,
                name: owner_host.name.clone(),
                os: Some(Os::Windows),
                version: PROTOCOL_VERSION,
                is_owner: true,
                addrs: vec![addr],
            })
            .await
            .unwrap();
        drop(disc_tx);

        let outcome = join_space_with_candidates(
            joiner_host,
            &joiner_id,
            bad_secret.psk(),
            &[],
            Some(disc_rx),
            Duration::from_millis(300),
        )
        .await;

        // The candidate advertised the code and rejected the handshake: the password is wrong.
        assert_eq!(outcome.unwrap_err(), JoinError::WrongPassword);
        let _ = owner_task.await;
    }

    #[tokio::test]
    async fn join_succeeds_with_and_without_password_and_rejects_wrong_password() {
        for (label, code, pw) in [
            ("without_password", "N0PW1-23456", None),
            ("with_password", "W1THP-ASS99", Some("correct-horse-battery")),
        ] {
            let secret = SpaceSecret::from_code_and_password(code, pw).unwrap();
            let wrong_secret =
                SpaceSecret::from_code_and_password(code, Some("wrong-password")).unwrap();
            let owner_host = sample_host(30, "Owner", Os::Windows);
            let joiner_host = sample_host(31, "Joiner", Os::MacOs);
            let owner_id = NodeIdentity::generate();
            let joiner_id = NodeIdentity::generate();
            let member_psk = generate_member_psk();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let real_psk = *secret.psk();
            let owner_host_c = owner_host.clone();
            let owner_id_c = owner_id.clone();

            let srv = tokio::spawn(async move {
                // First connection: wrong password must fail Noise msg3 on owner.
                let (s_bad, _) = listener.accept().await.unwrap();
                let err = crate::transport::noise_handshake_responder(
                    s_bad,
                    owner_id_c.noise_private(),
                    |mode| {
                        assert_eq!(mode, CONN_MODE_JOIN);
                        Ok(real_psk)
                    },
                )
                .await
                .err()
                .expect("wrong password must fail handshake");
                assert!(matches!(err, NetError::WrongSpaceCode(_)), "{label}: {err:?}");

                // Second connection: matching credentials succeed and admit joiner.
                let (s_ok, _) = listener.accept().await.unwrap();
                let mut hs = crate::transport::noise_handshake_responder(
                    s_ok,
                    owner_id_c.noise_private(),
                    |mode| {
                        assert_eq!(mode, CONN_MODE_JOIN);
                        Ok(real_psk)
                    },
                )
                .await
                .unwrap();
                let Message::JoinRequest { host, .. } = hs.reader.read_message().await.unwrap()
                else {
                    panic!("expected JoinRequest");
                };
                let st0 = create_initial_space_state(
                    &owner_host_c,
                    "Space".into(),
                    pw.is_some(),
                    &owner_id_c,
                );
                let st1 =
                    space_state_admit_member(&st0, &host, hs.remote_static_pub, &owner_id_c)
                        .unwrap();
                hs.writer
                    .write_message(&Message::JoinReply(JoinReply::Accepted {
                        space_state: st1,
                        member_psk,
                    }))
                    .await
                    .unwrap();
            });

            let bad_err = try_join_addr(addr, joiner_host.clone(), &joiner_id, wrong_secret.psk())
                .await
                .unwrap_err();
            assert_eq!(bad_err, JoinError::WrongCredentials, "{label}");

            let accepted = try_join_addr(addr, joiner_host.clone(), &joiner_id, secret.psk())
                .await
                .unwrap_or_else(|e| panic!("{label}: expected join success, got {e:?}"));
            assert_eq!(accepted.member_psk, member_psk);
            assert!(space_state_has_member(
                &accepted.space_state,
                joiner_host.id,
                joiner_id.noise_public()
            ));
            srv.await.unwrap();
        }
    }

    #[tokio::test]
    async fn fake_owner_and_malformed_pake_all_surface_wrong_credentials() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let real_secret =
            SpaceSecret::from_code_and_password("MALF0-RM3D1", Some("secret-pw")).unwrap();
        let fake_secret =
            SpaceSecret::from_code_and_password("MALF0-RM3D1", Some("fake-guess")).unwrap();
        let joiner_host = sample_host(40, "Joiner", Os::MacOs);
        let joiner_id = NodeIdentity::generate();

        // Find a 32-byte value that fails Ed25519 point decompression.
        let mut bad_point = [0u8; 32];
        for b in 0u8..=255 {
            let mut m = [0u8; crate::transport::SPAKE2_MSG_LEN];
            m[0] = b'B';
            m[1] = b;
            let (st, _) = spake2::Spake2::<spake2::Ed25519Group>::start_a(
                &spake2::Password::new(b"x"),
                &spake2::Identity::new(b"seam-join-initiator-v8"),
                &spake2::Identity::new(b"seam-join-owner-v8"),
            );
            if matches!(st.finish(&m), Err(spake2::Error::CorruptMessage)) {
                bad_point[0] = b;
                break;
            }
        }

        let mut bad_side = vec![0x00, crate::transport::SPAKE2_MSG_LEN as u8, b'A'];
        bad_side.extend_from_slice(&[0x11; 32]);

        let mut corrupt_point = vec![0x00, crate::transport::SPAKE2_MSG_LEN as u8, b'B'];
        corrupt_point.extend_from_slice(&bad_point);

        let mut wrong_len = vec![0x00, 0x10];
        wrong_len.extend_from_slice(&[0xAA; 16]);

        let raw_pake_cases: Vec<(&str, Vec<u8>)> = vec![
            ("truncated_header", vec![0x00]),
            ("wrong_length", wrong_len),
            ("oversized_length", vec![0xFF, 0xFF]),
            (
                "truncated_body",
                vec![0x00, crate::transport::SPAKE2_MSG_LEN as u8, b'B', 1, 2, 3, 4],
            ),
            ("wrong_side_byte", bad_side),
            ("corrupt_ed25519_point", corrupt_point),
        ];

        for (label, reply_bytes) in raw_pake_cases {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let srv = tokio::spawn(async move {
                let (mut s, _) = listener.accept().await.unwrap();
                let mut hdr = [0u8; 1 + 2 + crate::transport::SPAKE2_MSG_LEN];
                let _ = s.read_exact(&mut hdr).await;
                let _ = s.write_all(&reply_bytes).await;
                let _ = s.shutdown().await;
            });
            let err = try_join_addr(addr, joiner_host.clone(), &joiner_id, real_secret.psk())
                .await
                .unwrap_err();
            srv.await.unwrap();
            assert_eq!(
                err,
                JoinError::WrongCredentials,
                "{label}: malformed PAKE must surface WrongCredentials"
            );
        }

        // Fake owner that runs SPAKE2 with wrong guess, completes Noise msg2, and closes/forges reply.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let fake_id = NodeIdentity::generate();
        let fake_psk = *fake_secret.psk();
        let srv = tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let _ = crate::transport::noise_handshake_responder(s, fake_id.noise_private(), |_| {
                Ok(fake_psk)
            })
            .await;
        });
        let fake_err = try_join_addr(addr, joiner_host.clone(), &joiner_id, real_secret.psk())
            .await
            .unwrap_err();
        srv.await.unwrap();
        assert_eq!(fake_err, JoinError::WrongCredentials);

        // Fake owner that sends a valid SPAKE2 reply then sends bogus Noise msg2.
        let listener2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = tokio::spawn(async move {
            let (mut s, _) = listener2.accept().await.unwrap();
            let mut hdr = [0u8; 1 + 2 + crate::transport::SPAKE2_MSG_LEN];
            s.read_exact(&mut hdr).await.unwrap();
            let (_, y) = spake2::Spake2::<spake2::Ed25519Group>::start_b(
                &spake2::Password::new(fake_psk),
                &spake2::Identity::new(b"seam-join-initiator-v8"),
                &spake2::Identity::new(b"seam-join-owner-v8"),
            );
            let mut out = Vec::with_capacity(2 + y.len());
            out.extend_from_slice(&(y.len() as u16).to_be_bytes());
            out.extend_from_slice(&y);
            s.write_all(&out).await.unwrap();
            // Read Noise msg1 (2 + 48 bytes), then send invalid Noise msg2 length (4 bytes).
            let mut msg1 = [0u8; 2 + 48];
            let _ = s.read_exact(&mut msg1).await;
            let _ = s.write_all(&[0x00, 0x04, 1, 2, 3, 4]).await;
            let _ = s.shutdown().await;
        });
        let fake_msg2_err =
            try_join_addr(addr2, joiner_host, &joiner_id, real_secret.psk())
                .await
                .unwrap_err();
        srv2.await.unwrap();
        assert_eq!(fake_msg2_err, JoinError::WrongCredentials);
    }

    #[tokio::test]
    async fn v7_and_v8_join_mismatch_fails_cleanly_without_hanging() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let secret = SpaceSecret::from_code_and_password("V7V8M-1SMAT", Some("pw")).unwrap();
        let owner_host = sample_host(50, "V7Owner", Os::Windows);
        let joiner_host = sample_host(51, "V8Joiner", Os::MacOs);
        let joiner_id = NodeIdentity::generate();

        // 1. mDNS discovery: v8 joiner seeing a v7 owner (`ver=7`) reports VersionMismatch(8, 7)
        //    without even dialing.
        let old_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (disc_tx, disc_rx) = mpsc::channel(4);
        disc_tx
            .send(crate::discovery::DiscoveredPeer {
                host_id: owner_host.id,
                name: owner_host.name.clone(),
                os: Some(Os::Windows),
                version: 7,
                is_owner: true,
                addrs: vec![old_listener.local_addr().unwrap()],
            })
            .await
            .unwrap();

        // The browse stays open (`disc_tx` is alive), as it does in the app. The answer must not
        // wait for the whole discovery window.
        let mdns_started = Instant::now();
        let ver_err = join_space_with_candidates(
            joiner_host.clone(),
            &joiner_id,
            secret.psk(),
            &[],
            Some(disc_rx),
            DEFAULT_JOIN_DISCOVERY_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(
            mdns_started.elapsed() < Duration::from_secs(2),
            "version mismatch took {:?}",
            mdns_started.elapsed()
        );
        drop(disc_tx);
        assert!(
            timeout(Duration::from_millis(100), old_listener.accept())
                .await
                .is_err(),
            "must not dial a mismatched mDNS version"
        );
        assert_eq!(
            ver_err,
            JoinError::VersionMismatch {
                local: PROTOCOL_VERSION,
                remote: 7,
            }
        );
        assert!(ver_err.user_message().contains("v8"));
        assert!(ver_err.user_message().contains("v7"));

        // 2. Direct IP: v8 joiner dialing a simulated v7 owner (expects 48-byte Noise msg1 after
        //    CONN_MODE_JOIN, rejects 33-byte SPAKE2 X and closes immediately) fails quickly without hanging.
        let v7_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let v7_addr = v7_listener.local_addr().unwrap();
        let v7_owner = tokio::spawn(async move {
            let (mut s, _) = v7_listener.accept().await.unwrap();
            let mut mode = [0u8; 1];
            s.read_exact(&mut mode).await.unwrap();
            assert_eq!(mode[0], CONN_MODE_JOIN);
            let mut len_hdr = [0u8; 2];
            s.read_exact(&mut len_hdr).await.unwrap();
            let len = u16::from_be_bytes(len_hdr) as usize;
            assert_eq!(len, crate::transport::SPAKE2_MSG_LEN);
            let mut body = vec![0u8; len];
            s.read_exact(&mut body).await.unwrap();
            // v7 rejects len != 48 and closes immediately without replying.
            let _ = s.shutdown().await;
        });
        let started = Instant::now();
        let err = try_join_addr(v7_addr, joiner_host, &joiner_id, secret.psk())
            .await
            .unwrap_err();
        v7_owner.await.unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "v8 joiner -> v7 owner must fail immediately rather than hanging ({:?})",
            started.elapsed()
        );
        assert!(matches!(err, JoinError::Other(_)));

        // 3. Direct IP: simulated v7 joiner (sends [0x02][u16 len=48][48 bytes]) dialing a real v8
        //    owner fails immediately without hanging and receives 0 bytes.
        let v8_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let v8_addr = v8_listener.local_addr().unwrap();
        let owner_id = NodeIdentity::generate();
        let real_psk = *secret.psk();
        let v8_owner = tokio::spawn(async move {
            let (s, _) = v8_listener.accept().await.unwrap();
            crate::transport::noise_handshake_responder(s, owner_id.noise_private(), |_| {
                Ok(real_psk)
            })
            .await
        });

        let started_rev = Instant::now();
        let mut cli = TcpStream::connect(v8_addr).await.unwrap();
        let mut v7_frame = vec![CONN_MODE_JOIN, 0x00, 48];
        v7_frame.extend_from_slice(&[0x55; 48]);
        cli.write_all(&v7_frame).await.unwrap();
        let mut resp = [0u8; 64];
        let n = timeout(Duration::from_secs(1), cli.read(&mut resp))
            .await
            .expect("v7 joiner -> v8 owner must not hang");
        match n {
            Ok(0) | Err(_) => {}
            Ok(bytes) => panic!("v8 owner must close without sending PAKE bytes to v7 joiner, sent {bytes}"),
        }
        assert!(
            started_rev.elapsed() < Duration::from_secs(1),
            "v7 joiner -> v8 owner took too long: {:?}",
            started_rev.elapsed()
        );
        assert!(v8_owner.await.unwrap().is_err());
    }
}
