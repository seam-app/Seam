//! Wire metadata types for cross-host clipboard synchronization (SPEC §F).

use serde::{Deserialize, Serialize};

use crate::HostId;

/// High-level classification of a clipboard payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ClipboardKind {
    /// Plain UTF-8 text, optionally paired with HTML markup.
    Text,
    /// PNG-encoded raster image.
    Image,
    /// One or more files and/or directories transferred over the bulk TCP lane.
    Files,
}

/// Metadata-only clipboard announcement broadcast to all Space peers when a host's clipboard
/// changes. Actual content is pushed only when focus moves to a target host (`FocusGrant` /
/// `Focus`), over the separate encrypted bulk TCP connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardMeta {
    /// Space-wide Lamport sequence number (higher wins; ties broken by higher `origin`).
    pub seq: u64,
    /// Host that holds the source clipboard content.
    pub origin: HostId,
    /// Content classification.
    pub kind: ClipboardKind,
    /// Short human-readable name shown in transfer progress (e.g. `"photo.png"`, `"3 files"`).
    pub summary_name: String,
    /// Total payload bytes (encoded inline bytes, or sum of regular file sizes).
    pub total_bytes: u64,
    /// Number of regular files (`1` for inline payloads).
    pub file_count: u32,
}

/// Deterministic total order for comparing two [`ClipboardMeta`] offers:
/// higher `seq` wins; equal `seq` breaks ties by higher `origin` [`HostId`].
#[inline]
pub fn clipboard_meta_precedes(candidate: &ClipboardMeta, current: &ClipboardMeta) -> bool {
    (candidate.seq, candidate.origin) > (current.seq, current.origin)
}

/// One sanitized, relative name in a promised tree, in bulk stream order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromisedEntry {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified_ms: u64,
}
