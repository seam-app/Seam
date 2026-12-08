//! Application datagrams use the authenticated UDP transport in [`crate::udp`]. Audio has its
//! own nonce sequence, replay window, bounded send queue, and AF41 socket. Input has priority.

use std::sync::Arc;

use seam_proto::HostId;

/// Maximum application payload that fits within the minimum IPv6 MTU after encryption.
pub const MAX_DATAGRAM_PAYLOAD: usize = 1200;

/// Largest encrypted lane datagram, including the transport header and authentication tag.
pub const MAX_DATAGRAM_WIRE: usize = crate::udp::MAX_UDP_PACKET;

/// Logical datagram lane multiplexed over a peer's encrypted UDP channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DatagramLane {
    /// Real-time Opus audio packets.
    Audio = 1,
}

impl DatagramLane {
    /// Decode an application lane ID from the authenticated UDP header.
    #[inline]
    pub(crate) fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Audio),
            _ => None,
        }
    }
}

/// Callback invoked on the UDP RX thread when an authenticated lane datagram arrives.
///
/// Implementations MUST be non-blocking (e.g. `try_send` into a bounded channel) so they never
/// stall the UDP receiver thread.
pub type DatagramHandler = Arc<dyn Fn(HostId, DatagramLane, Vec<u8>) + Send + Sync>;
