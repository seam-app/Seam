use seam_proto::{HostId, ProtoError};
use thiserror::Error;

/// Errors produced by `seam-net` secret derivation, discovery, transport, and peer management.
#[derive(Debug, Error)]
pub enum NetError {
    #[error("invalid space join code: {0}")]
    InvalidJoinCode(String),

    #[error("Noise handshake failed: {0}")]
    HandshakeFailed(String),

    #[error("wrong code or password: {0}")]
    WrongSpaceCode(String),

    #[error("protocol version mismatch (local={local}, remote={remote})")]
    VersionMismatch {
        local: u16,
        remote: u16,
        /// Present only if the Noise static key matches the claimed member in signed Space state.
        host_id: Option<HostId>,
    },

    #[error("peer rejected: {0}")]
    PeerRejected(String),

    #[error("rate limited (per-IP backoff)")]
    RateLimited,

    #[error("frame payload size {len} exceeds maximum {max} bytes")]
    FrameTooLarge { len: usize, max: usize },

    #[error("encrypted transport error: {0}")]
    Crypto(String),

    #[error("identity key error: {0}")]
    Identity(String),

    #[error("protocol framing error: {0}")]
    Proto(#[from] ProtoError),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("peer {0} is not connected")]
    NotConnected(HostId),

    #[error("UDP transport is unavailable for this peer")]
    UdpUnavailable,

    #[error("key derivation failed: {0}")]
    Kdf(String),
}
