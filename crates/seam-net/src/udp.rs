//! Encrypted, loss-tolerant, adaptive-coalescing UDP datagram channel for pointer motion,
//! idle-only Wi-Fi power-save keepalives, active latency/jitter benchmarking, and a generic
//! encrypted datagram lane ([`DatagramLane::Audio`]) for real-time audio streaming.
//!
//! # Multi-lane UDP design (for `seam-audio` and other consumers)
//!
//! Each peer link derives directional ChaCha20-Poly1305 keys and 32-bit demux session IDs from
//! the Noise `XXpsk3` handshake hash + encrypted `Hello` nonces ([`UdpSessionKeys`]). Multiple
//! logical lanes share those session keys with:
//! - **Disjoint 96-bit AEAD nonces**: `[lane: u8, 0, 0, 0, seq: u64 LE]` (and `lane` is also
//!   authenticated in the 11-byte cleartext header AAD so ciphertexts can never be moved across lanes).
//! - **Independent 1024-packet sliding replay windows** per lane so high-rate audio packets can
//!   never evict input packets from the input replay window (or vice-versa).
//! - **Strict transmit priority & per-lane DSCP**: input (DSCP EF 46) always
//!   preempts [`DatagramLane::Audio`] (DSCP AF41 34, sent via a separate TX socket so audio bursts
//!   never share kernel send buffers with input).
//!
//! ## Using the Audio datagram lane
//! - **Send**: call [`crate::PeerHandle::send_datagram`] or [`crate::NetNode::send_datagram`] with
//!   `DatagramLane::Audio` and an opaque payload (`1..=MAX_AUDIO_DATAGRAM_PAYLOAD` bytes, e.g. Opus
//!   frame + audio header). Returns `Err(NetError::UdpUnavailable)` if UDP has fallen back to TCP.
//! - **Receive**: either register a zero-hop callback via [`crate::NetNode::set_datagram_handler`]
//!   (invoked directly on `seam-udp-rx`, ideal for feeding a jitter buffer) or consume
//!   [`crate::NetEvent::Datagram`] from the node's event receiver.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use chacha20poly1305::aead::AeadInPlace;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce, Tag};
use seam_proto::{HostId, Motion};
use sha2::{Digest, Sha256};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::sync::Notify;
use zeroize::Zeroize;

#[cfg(feature = "input-bench")]
use crate::input_trace::{self, Stage};
use crate::datagram::{DatagramHandler, DatagramLane, MAX_DATAGRAM_PAYLOAD};
use crate::gauges::{Outbound, Reject};
use crate::membership::IpBackoffTracker;
use crate::multipath::{self, MultipathConfig, PathSet, ReliableRx, ReliableTx};
use crate::priority::UdpThreadPriority;
use crate::qos::{set_socket_dscp, DSCP_AF41, DSCP_EF};
use crate::stats::{
    MotionJitterTracker, MotionStatsSnapshot, PacketLossTracker, PeerLinkMetrics, RingRecorder,
};
use crate::NetError;

/// Sliding replay-protection window size (1024 datagram sequence numbers).
pub const REPLAY_WINDOW_SIZE: u64 = 1024;

/// Default UDP keepalive interval when a peer link is **idle** (100 ms prevents Wi-Fi PS sleep;
/// suppressed completely while motion or other UDP traffic is flowing).
pub const DEFAULT_UDP_KEEPALIVE_INTERVAL: Duration = Duration::from_millis(100);

/// Default duration after link-up with pings flowing and zero received UDP datagrams before
/// automatically falling back to sending Motion over TCP.
pub const DEFAULT_UDP_FALLBACK_TIMEOUT: Duration = Duration::from_secs(2);

/// Ignore brief radio stalls before re-probing a silent peer path.
pub(crate) const PATH_PROBE_DELAY: Duration = Duration::from_millis(500);

/// Compact cleartext authenticated header length:
/// `[session_id: u32 LE (4B)][lane: u8 (1B)][seq: u48 LE (6B)]` = 11 bytes.
const UDP_HEADER_LEN: usize = 11;

/// Poly1305 authentication tag length.
const UDP_TAG_LEN: usize = 16;

/// Maximum 48-bit sequence number before refusing further sends (281 trillion packets per lane
/// without ever wrapping or reusing an AEAD nonce).
const MAX_UDP_SEQ: u64 = (1u64 << 48) - 2;

/// Maximum plaintext bytes for an input control/motion packet.
const MAX_INPUT_PLAINTEXT: usize = 64;

/// Maximum plaintext bytes on the input lane when multipath is on: a key datagram carries up
/// to three events.
const MAX_MULTIPATH_PLAINTEXT: usize = 256;

/// Maximum application payload bytes for a [`DatagramLane::Audio`] datagram (fits comfortably
/// inside 1280-byte IPv6 minimum MTU and 1500-byte Ethernet MTU without fragmentation).
pub const MAX_AUDIO_DATAGRAM_PAYLOAD: usize = MAX_DATAGRAM_PAYLOAD;

/// Maximum wire datagram length across all lanes (`11 + 1200 + 16 = 1227` bytes).
pub const MAX_UDP_PACKET: usize = UDP_HEADER_LEN + MAX_AUDIO_DATAGRAM_PAYLOAD + UDP_TAG_LEN;

/// Wire lane byte for high-priority pointer motion, keepalives, and bench probes (DSCP EF 46).
const WIRE_LANE_INPUT: u8 = 0;

/// Maximum queued outbound audio datagrams per peer before dropping the oldest frame.
const MAX_PENDING_AUDIO_PER_PEER: usize = 64;

/// Maximum audio datagrams drained per peer per TX iteration before re-checking input motion.
const MAX_AUDIO_BURST_PER_TICK: usize = 4;

/// Adaptive motion coalescing interval for high-rate sources (≥ 400 Hz gaming mice): 3 ms (~333 Hz).
const MOTION_PACE_HIGH_RATE: Duration = Duration::from_millis(3);

/// Adaptive motion coalescing interval for medium-rate sources (200–400 Hz): 2 ms (~500 Hz).
const MOTION_PACE_MED_RATE: Duration = Duration::from_millis(2);

/// Maximum time the oldest unsent delta should wait for further coalescing.
const MAX_MOTION_HOLD: Duration = Duration::from_millis(2);

const KIND_MOTION: u8 = 0x01;
const KIND_KEEPALIVE: u8 = 0x02;
const KIND_BENCH_PING: u8 = 0x03;
const KIND_BENCH_PONG: u8 = 0x04;
/// Compact lossless Motion encoding when `epoch`/`seq` fit in `u32` and `cum_dx`/`cum_dy` are
/// exact in `f32`: 17 B plaintext → 44 B total UDP payload (32% smaller than v0.2's 65 B).
const KIND_MOTION_COMPACT: u8 = 0x05;
/// Multipath only (see [`crate::multipath`]): sent to a peer only after its hello.
const KIND_PATH_OFFER: u8 = 0x06;
const KIND_RELIABLE: u8 = 0x09;

/// Multipath: wire lane of path probes and their answers. They travel to and from addresses
/// that may not work, so they have their own sequence numbers and replay window: a probe
/// that never arrives must not look like a lost input packet.
const WIRE_LANE_PATH: u8 = 2;
const PATH_PROBE: u8 = 0x01;
const PATH_ECHO: u8 = 0x02;

/// Optional deterministic fault injection for testing UDP loss, reordering, and firewall blocking.
#[derive(Debug, Clone, Copy, Default)]
pub struct UdpFaultConfig {
    /// If `true`, drop every outgoing UDP datagram (simulates firewall blocking UDP to test
    /// the 2-second fallback to TCP).
    pub block_udp: bool,
    /// Percentage (`0..=100`) of outgoing `Motion` datagrams to drop deterministically.
    pub drop_percent: u8,
    /// When `> 1`, buffer up to this many outgoing `Motion` datagrams and emit them in reversed
    /// order to exercise out-of-order delivery and cumulative self-healing.
    pub reorder_depth: usize,
    /// Non-zero PRNG seed for deterministic drops.
    pub seed: u64,
    /// The multipath prototype's switch. Not a fault: it rides here because this is the one
    /// UDP setting that already reaches the channel from every caller. Faults above apply to
    /// the first path only.
    pub multipath: MultipathConfig,
}

/// 1024-bit sliding replay-protection window for UDP datagram sequence numbers (`seq >= 1`).
///
/// Security contract: call [`Self::check`] before AEAD decryption, and call [`Self::accept`]
/// **only after** AEAD tag verification succeeds so unauthenticated packets can never advance
/// `max_seq`.
#[derive(Debug, Clone)]
pub struct ReplayWindow {
    first_seq: u64,
    max_seq: u64,
    accepted_count: u64,
    bitmap: [u64; 16], // 16 * 64 = 1024 bits
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayWindow {
    pub fn new() -> Self {
        Self {
            first_seq: 0,
            max_seq: 0,
            accepted_count: 0,
            bitmap: [0u64; 16],
        }
    }

    /// Cumulative missing sequence numbers observed between the earliest and highest accepted
    /// datagrams on this lane.
    #[inline]
    pub fn lost_packets(&self) -> u64 {
        if self.accepted_count == 0 {
            0
        } else {
            let expected = self.max_seq.saturating_sub(self.first_seq).saturating_add(1);
            expected.saturating_sub(self.accepted_count)
        }
    }

    /// Read-only check: returns `true` iff `seq` is valid (`>= 1`), within the 1024-packet window,
    /// and has not been seen before.
    #[inline]
    pub fn check(&self, seq: u64) -> bool {
        if seq == 0 {
            return false;
        }
        if seq > self.max_seq {
            return true;
        }
        let diff = self.max_seq - seq;
        if diff >= REPLAY_WINDOW_SIZE {
            return false;
        }
        let word = ((seq as usize) >> 6) & 15;
        let bit = 1u64 << (seq & 63);
        (self.bitmap[word] & bit) == 0
    }

    /// Record an authenticated `seq` as received. Returns `false` if duplicate/too-old/zero.
    #[inline]
    pub fn accept(&mut self, seq: u64) -> bool {
        if !self.check(seq) {
            return false;
        }
        if seq > self.max_seq {
            let shift = seq - self.max_seq;
            if shift >= REPLAY_WINDOW_SIZE {
                self.bitmap = [0u64; 16];
            } else {
                for s in (self.max_seq + 1)..=seq {
                    let word = ((s as usize) >> 6) & 15;
                    let bit = 1u64 << (s & 63);
                    self.bitmap[word] &= !bit;
                }
            }
            let word = ((seq as usize) >> 6) & 15;
            let bit = 1u64 << (seq & 63);
            self.bitmap[word] |= bit;
            self.max_seq = seq;
        } else {
            let word = ((seq as usize) >> 6) & 15;
            let bit = 1u64 << (seq & 63);
            self.bitmap[word] |= bit;
        }
        if self.first_seq == 0 || seq < self.first_seq {
            self.first_seq = seq;
        }
        self.accepted_count = self.accepted_count.saturating_add(1);
        true
    }
}

/// Directional ChaCha20-Poly1305 session keys and 32-bit demux session IDs derived from the
/// Noise handshake hash and the two peers' encrypted `Hello` random nonces.
#[derive(Clone)]
pub struct UdpSessionKeys {
    pub tx_session_id: u32,
    pub tx_key: [u8; 32],
    pub rx_session_id: u32,
    pub rx_key: [u8; 32],
}

impl Drop for UdpSessionKeys {
    fn drop(&mut self) {
        self.tx_key.zeroize();
        self.rx_key.zeroize();
    }
}

impl UdpSessionKeys {
    /// Derive independent directional UDP keys & session IDs bound to the Noise `XXpsk3`
    /// handshake hash (which commits to both static keys, ephemerals, and PSK) and the two
    /// peers' per-connection random nonces exchanged inside encrypted `Message::Hello`.
    pub fn derive(
        handshake_hash: &[u8; 32],
        init_nonce: &[u8; 32],
        resp_nonce: &[u8; 32],
        is_initiator: bool,
    ) -> Self {
        let key_i2r = derive_32(
            b"seam-udp-v3-xxpsk3-key-i2r",
            handshake_hash,
            init_nonce,
            resp_nonce,
        );
        let key_r2i = derive_32(
            b"seam-udp-v3-xxpsk3-key-r2i",
            handshake_hash,
            init_nonce,
            resp_nonce,
        );
        let sid_i2r = derive_u32(
            b"seam-udp-v3-xxpsk3-sid-i2r",
            handshake_hash,
            init_nonce,
            resp_nonce,
        );
        let sid_r2i = derive_u32(
            b"seam-udp-v3-xxpsk3-sid-r2i",
            handshake_hash,
            init_nonce,
            resp_nonce,
        );

        if is_initiator {
            Self {
                tx_session_id: sid_i2r,
                tx_key: key_i2r,
                rx_session_id: sid_r2i,
                rx_key: key_r2i,
            }
        } else {
            Self {
                tx_session_id: sid_r2i,
                tx_key: key_r2i,
                rx_session_id: sid_i2r,
                rx_key: key_i2r,
            }
        }
    }
}

fn derive_32(label: &[u8], hh: &[u8; 32], init_n: &[u8; 32], resp_n: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(label);
    h.update(hh);
    h.update(init_n);
    h.update(resp_n);
    let out = h.finalize();
    let mut key = [0u8; 32];
    key.copy_from_slice(&out[..32]);
    key
}

fn derive_u32(label: &[u8], hh: &[u8; 32], init_n: &[u8; 32], resp_n: &[u8; 32]) -> u32 {
    let bytes = derive_32(label, hh, init_n, resp_n);
    let v = u32::from_le_bytes(bytes[..4].try_into().expect("4 bytes"));
    if v == 0 { 1 } else { v }
}

/// Decoded payload carried inside an authenticated input UDP datagram.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UdpPacket {
    Motion(Motion),
    Keepalive { t_us: u64 },
    BenchPing { seq: u64, sent_us: u64 },
    BenchPong { seq: u64, sent_us: u64 },
}

/// What an authenticated input-lane datagram held.
pub(crate) enum InputDatagram {
    Packet(UdpPacket),
    /// Multipath: the peer's further addresses.
    PathOffer(Vec<SocketAddr>),
    /// Multipath: numbered key, button and scroll events (see [`ReliableRx`]).
    Reliable(Vec<u8>),
}

#[inline]
fn make_nonce(lane_byte: u8, seq: u64) -> Nonce {
    let mut n = [0u8; 12];
    n[0] = lane_byte;
    n[4..12].copy_from_slice(&seq.to_le_bytes());
    *Nonce::from_slice(&n)
}

#[inline]
fn encode_header(session_id: u32, lane_byte: u8, seq: u64, out: &mut [u8]) {
    out[0..4].copy_from_slice(&session_id.to_le_bytes());
    out[4] = lane_byte;
    let seq_bytes = seq.to_le_bytes();
    out[5..11].copy_from_slice(&seq_bytes[..6]);
}

#[inline]
fn decode_header(datagram: &[u8]) -> Option<(u32, u8, u64)> {
    if datagram.len() < UDP_HEADER_LEN {
        return None;
    }
    let session_id = u32::from_le_bytes(datagram[0..4].try_into().ok()?);
    let lane_byte = datagram[4];
    let mut seq_bytes = [0u8; 8];
    seq_bytes[..6].copy_from_slice(&datagram[5..11]);
    let seq = u64::from_le_bytes(seq_bytes);
    Some((session_id, lane_byte, seq))
}

#[inline]
fn fits_compact_motion(m: &Motion) -> bool {
    m.epoch <= u64::from(u32::MAX)
        && m.seq <= u64::from(u32::MAX)
        && m.cum_dx.is_finite()
        && m.cum_dy.is_finite()
        && f64::from(m.cum_dx as f32) == m.cum_dx
        && f64::from(m.cum_dy as f32) == m.cum_dy
}

/// Serialize and AEAD-encrypt an Input-lane `packet` into stack buffer `out`, returning total byte length.
pub fn encrypt_udp_packet(
    cipher: &ChaCha20Poly1305,
    session_id: u32,
    seq: u64,
    packet: &UdpPacket,
    out: &mut [u8; MAX_UDP_PACKET],
) -> usize {
    encode_header(session_id, WIRE_LANE_INPUT, seq, out);

    let pt_len = match *packet {
        UdpPacket::Motion(m) if fits_compact_motion(&m) => {
            out[UDP_HEADER_LEN] = KIND_MOTION_COMPACT;
            out[UDP_HEADER_LEN + 1..UDP_HEADER_LEN + 5]
                .copy_from_slice(&(m.epoch as u32).to_le_bytes());
            out[UDP_HEADER_LEN + 5..UDP_HEADER_LEN + 9]
                .copy_from_slice(&(m.seq as u32).to_le_bytes());
            out[UDP_HEADER_LEN + 9..UDP_HEADER_LEN + 13]
                .copy_from_slice(&(m.cum_dx as f32).to_le_bytes());
            out[UDP_HEADER_LEN + 13..UDP_HEADER_LEN + 17]
                .copy_from_slice(&(m.cum_dy as f32).to_le_bytes());
            17
        }
        UdpPacket::Motion(m) => {
            out[UDP_HEADER_LEN] = KIND_MOTION;
            out[UDP_HEADER_LEN + 1..UDP_HEADER_LEN + 9].copy_from_slice(&m.epoch.to_le_bytes());
            out[UDP_HEADER_LEN + 9..UDP_HEADER_LEN + 17].copy_from_slice(&m.seq.to_le_bytes());
            out[UDP_HEADER_LEN + 17..UDP_HEADER_LEN + 25].copy_from_slice(&m.cum_dx.to_le_bytes());
            out[UDP_HEADER_LEN + 25..UDP_HEADER_LEN + 33].copy_from_slice(&m.cum_dy.to_le_bytes());
            33
        }
        UdpPacket::Keepalive { t_us } => {
            out[UDP_HEADER_LEN] = KIND_KEEPALIVE;
            out[UDP_HEADER_LEN + 1..UDP_HEADER_LEN + 9].copy_from_slice(&t_us.to_le_bytes());
            9
        }
        UdpPacket::BenchPing { seq: bseq, sent_us } => {
            out[UDP_HEADER_LEN] = KIND_BENCH_PING;
            out[UDP_HEADER_LEN + 1..UDP_HEADER_LEN + 9].copy_from_slice(&bseq.to_le_bytes());
            out[UDP_HEADER_LEN + 9..UDP_HEADER_LEN + 17].copy_from_slice(&sent_us.to_le_bytes());
            17
        }
        UdpPacket::BenchPong { seq: bseq, sent_us } => {
            out[UDP_HEADER_LEN] = KIND_BENCH_PONG;
            out[UDP_HEADER_LEN + 1..UDP_HEADER_LEN + 9].copy_from_slice(&bseq.to_le_bytes());
            out[UDP_HEADER_LEN + 9..UDP_HEADER_LEN + 17].copy_from_slice(&sent_us.to_le_bytes());
            17
        }
    };

    let nonce = make_nonce(WIRE_LANE_INPUT, seq);
    let mut aad = [0u8; UDP_HEADER_LEN];
    aad.copy_from_slice(&out[..UDP_HEADER_LEN]);

    let tag = cipher
        .encrypt_in_place_detached(
            &nonce,
            &aad,
            &mut out[UDP_HEADER_LEN..UDP_HEADER_LEN + pt_len],
        )
        .expect("ChaCha20Poly1305 in-place encrypt");
    out[UDP_HEADER_LEN + pt_len..UDP_HEADER_LEN + pt_len + UDP_TAG_LEN]
        .copy_from_slice(tag.as_slice());

    UDP_HEADER_LEN + pt_len + UDP_TAG_LEN
}

/// Multipath: a path probe (`PATH_PROBE`) or its answer (`PATH_ECHO`) on the path lane.
fn encrypt_path_packet(
    cipher: &ChaCha20Poly1305,
    session_id: u32,
    seq: u64,
    kind: u8,
    token: u64,
    out: &mut [u8; MAX_UDP_PACKET],
) -> usize {
    encode_header(session_id, WIRE_LANE_PATH, seq, out);
    out[UDP_HEADER_LEN] = kind;
    out[UDP_HEADER_LEN + 1..UDP_HEADER_LEN + 9].copy_from_slice(&token.to_le_bytes());
    let nonce = make_nonce(WIRE_LANE_PATH, seq);
    let mut aad = [0u8; UDP_HEADER_LEN];
    aad.copy_from_slice(&out[..UDP_HEADER_LEN]);
    let tag = cipher
        .encrypt_in_place_detached(&nonce, &aad, &mut out[UDP_HEADER_LEN..UDP_HEADER_LEN + 9])
        .expect("ChaCha20Poly1305 in-place encrypt");
    out[UDP_HEADER_LEN + 9..UDP_HEADER_LEN + 9 + UDP_TAG_LEN].copy_from_slice(tag.as_slice());
    UDP_HEADER_LEN + 9 + UDP_TAG_LEN
}

/// Multipath: verify and open a path-lane datagram: `(kind, token)`.
fn decrypt_path_packet(
    cipher: &ChaCha20Poly1305,
    replay: &mut ReplayWindow,
    datagram: &[u8],
) -> Option<(u8, u64)> {
    if datagram.len() != UDP_HEADER_LEN + 9 + UDP_TAG_LEN {
        return None;
    }
    let (_sid, lane_byte, seq) = decode_header(datagram)?;
    if lane_byte != WIRE_LANE_PATH || !replay.check(seq) {
        return None;
    }
    let mut pt = [0u8; 9];
    pt.copy_from_slice(&datagram[UDP_HEADER_LEN..UDP_HEADER_LEN + 9]);
    let tag = Tag::from_slice(&datagram[UDP_HEADER_LEN + 9..]);
    cipher
        .decrypt_in_place_detached(&make_nonce(WIRE_LANE_PATH, seq), &datagram[..UDP_HEADER_LEN], &mut pt, tag)
        .ok()?;
    if !replay.accept(seq) {
        return None;
    }
    matches!(pt[0], PATH_PROBE | PATH_ECHO)
        .then(|| (pt[0], u64::from_le_bytes(pt[1..9].try_into().expect("8 bytes"))))
}

/// Multipath: AEAD-encrypt an input-lane datagram of `kind` with a variable `payload`.
fn encrypt_input_payload(
    cipher: &ChaCha20Poly1305,
    session_id: u32,
    seq: u64,
    kind: u8,
    payload: &[u8],
    out: &mut [u8; MAX_UDP_PACKET],
) -> Option<usize> {
    if payload.len() + 1 > MAX_MULTIPATH_PLAINTEXT {
        return None;
    }
    encode_header(session_id, WIRE_LANE_INPUT, seq, out);
    let pt_len = payload.len() + 1;
    out[UDP_HEADER_LEN] = kind;
    out[UDP_HEADER_LEN + 1..UDP_HEADER_LEN + pt_len].copy_from_slice(payload);
    let nonce = make_nonce(WIRE_LANE_INPUT, seq);
    let mut aad = [0u8; UDP_HEADER_LEN];
    aad.copy_from_slice(&out[..UDP_HEADER_LEN]);
    let tag = cipher
        .encrypt_in_place_detached(&nonce, &aad, &mut out[UDP_HEADER_LEN..UDP_HEADER_LEN + pt_len])
        .ok()?;
    out[UDP_HEADER_LEN + pt_len..UDP_HEADER_LEN + pt_len + UDP_TAG_LEN]
        .copy_from_slice(tag.as_slice());
    Some(UDP_HEADER_LEN + pt_len + UDP_TAG_LEN)
}

/// AEAD-encrypt a raw lane payload (e.g. [`DatagramLane::Audio`]) into `out`, returning wire length.
pub fn encrypt_lane_datagram(
    cipher: &ChaCha20Poly1305,
    session_id: u32,
    lane: DatagramLane,
    seq: u64,
    payload: &[u8],
    out: &mut [u8; MAX_UDP_PACKET],
) -> Option<usize> {
    if payload.is_empty() || payload.len() > MAX_AUDIO_DATAGRAM_PAYLOAD {
        return None;
    }
    let lane_byte = lane as u8;
    encode_header(session_id, lane_byte, seq, out);
    let pt_len = payload.len();
    out[UDP_HEADER_LEN..UDP_HEADER_LEN + pt_len].copy_from_slice(payload);

    let nonce = make_nonce(lane_byte, seq);
    let mut aad = [0u8; UDP_HEADER_LEN];
    aad.copy_from_slice(&out[..UDP_HEADER_LEN]);

    let tag = cipher
        .encrypt_in_place_detached(
            &nonce,
            &aad,
            &mut out[UDP_HEADER_LEN..UDP_HEADER_LEN + pt_len],
        )
        .ok()?;
    out[UDP_HEADER_LEN + pt_len..UDP_HEADER_LEN + pt_len + UDP_TAG_LEN]
        .copy_from_slice(tag.as_slice());

    Some(UDP_HEADER_LEN + pt_len + UDP_TAG_LEN)
}

/// Verify replay window, AEAD-decrypt, record sequence number, and parse an Input-lane UDP datagram.
pub fn decrypt_udp_packet(
    cipher: &ChaCha20Poly1305,
    replay: &mut ReplayWindow,
    datagram: &[u8],
) -> Option<(u64, UdpPacket)> {
    match decrypt_input_datagram(cipher, replay, datagram, false)? {
        (seq, InputDatagram::Packet(packet)) => Some((seq, packet)),
        _ => None,
    }
}

/// [`decrypt_udp_packet`] that also understands the multipath kinds when `multipath` is on.
/// With it off they are what they are to an older peer: unknown, and ignored.
pub(crate) fn decrypt_input_datagram(
    cipher: &ChaCha20Poly1305,
    replay: &mut ReplayWindow,
    datagram: &[u8],
    multipath: bool,
) -> Option<(u64, InputDatagram)> {
    open_input(cipher, replay, datagram, multipath).ok()
}

fn open_input(
    cipher: &ChaCha20Poly1305,
    replay: &mut ReplayWindow,
    datagram: &[u8],
    multipath: bool,
) -> Result<(u64, InputDatagram), Reject> {
    let max_plaintext = if multipath { MAX_MULTIPATH_PLAINTEXT } else { MAX_INPUT_PLAINTEXT };
    let max_input_wire = UDP_HEADER_LEN + max_plaintext + UDP_TAG_LEN;
    if datagram.len() < UDP_HEADER_LEN + 1 + UDP_TAG_LEN || datagram.len() > max_input_wire {
        return Err(Reject::Format);
    }

    let (_sid, lane_byte, seq) = decode_header(datagram).ok_or(Reject::Format)?;
    if lane_byte != WIRE_LANE_INPUT {
        return Err(Reject::Format);
    }
    if !replay.check(seq) {
        return Err(Reject::Replay);
    }

    let pt_len = datagram.len() - UDP_HEADER_LEN - UDP_TAG_LEN;
    let mut pt_buf = [0u8; MAX_MULTIPATH_PLAINTEXT];
    pt_buf[..pt_len].copy_from_slice(&datagram[UDP_HEADER_LEN..UDP_HEADER_LEN + pt_len]);
    let tag = Tag::from_slice(&datagram[UDP_HEADER_LEN + pt_len..]);
    let nonce = make_nonce(WIRE_LANE_INPUT, seq);
    let aad = &datagram[..UDP_HEADER_LEN];

    cipher
        .decrypt_in_place_detached(&nonce, aad, &mut pt_buf[..pt_len], tag)
        .map_err(|_| Reject::Auth)?;

    // Authenticate first, advance replay window only after tag verification succeeds!
    if !replay.accept(seq) {
        return Err(Reject::Replay);
    }
    parse_input(seq, &pt_buf[..pt_len], multipath).ok_or(Reject::Format)
}

fn parse_input(seq: u64, pt_buf: &[u8], multipath: bool) -> Option<(u64, InputDatagram)> {
    let pt_len = pt_buf.len();
    let packet = match pt_buf[0] {
        KIND_MOTION_COMPACT if pt_len == 17 => {
            let cum_dx = f64::from(f32::from_le_bytes(pt_buf[9..13].try_into().ok()?));
            let cum_dy = f64::from(f32::from_le_bytes(pt_buf[13..17].try_into().ok()?));
            if !cum_dx.is_finite() || !cum_dy.is_finite() {
                return None;
            }
            UdpPacket::Motion(Motion {
                epoch: u64::from(u32::from_le_bytes(pt_buf[1..5].try_into().ok()?)),
                seq: u64::from(u32::from_le_bytes(pt_buf[5..9].try_into().ok()?)),
                cum_dx,
                cum_dy,
            })
        }
        KIND_MOTION if pt_len == 33 => {
            let cum_dx = f64::from_le_bytes(pt_buf[17..25].try_into().ok()?);
            let cum_dy = f64::from_le_bytes(pt_buf[25..33].try_into().ok()?);
            if !cum_dx.is_finite() || !cum_dy.is_finite() {
                return None;
            }
            UdpPacket::Motion(Motion {
                epoch: u64::from_le_bytes(pt_buf[1..9].try_into().ok()?),
                seq: u64::from_le_bytes(pt_buf[9..17].try_into().ok()?),
                cum_dx,
                cum_dy,
            })
        }
        KIND_KEEPALIVE if pt_len == 9 => UdpPacket::Keepalive {
            t_us: u64::from_le_bytes(pt_buf[1..9].try_into().ok()?),
        },
        KIND_BENCH_PING if pt_len == 17 => UdpPacket::BenchPing {
            seq: u64::from_le_bytes(pt_buf[1..9].try_into().ok()?),
            sent_us: u64::from_le_bytes(pt_buf[9..17].try_into().ok()?),
        },
        KIND_BENCH_PONG if pt_len == 17 => UdpPacket::BenchPong {
            seq: u64::from_le_bytes(pt_buf[1..9].try_into().ok()?),
            sent_us: u64::from_le_bytes(pt_buf[9..17].try_into().ok()?),
        },
        KIND_PATH_OFFER if multipath => {
            return Some((seq, InputDatagram::PathOffer(multipath::decode_offer(&pt_buf[1..pt_len])?)));
        }
        KIND_RELIABLE if multipath => {
            return Some((seq, InputDatagram::Reliable(pt_buf[1..pt_len].to_vec())));
        }
        _ => return None,
    };

    Some((seq, InputDatagram::Packet(packet)))
}

/// Verify replay window and AEAD-decrypt a non-Input lane datagram (e.g. [`DatagramLane::Audio`]).
pub fn decrypt_lane_datagram(
    cipher: &ChaCha20Poly1305,
    expected_lane: DatagramLane,
    replay: &mut ReplayWindow,
    datagram: &[u8],
) -> Option<(u64, Vec<u8>)> {
    if datagram.len() < UDP_HEADER_LEN + 1 + UDP_TAG_LEN || datagram.len() > MAX_UDP_PACKET {
        return None;
    }

    let (_sid, lane_byte, seq) = decode_header(datagram)?;
    if lane_byte != expected_lane as u8 || !replay.check(seq) {
        return None;
    }

    let pt_len = datagram.len() - UDP_HEADER_LEN - UDP_TAG_LEN;
    let mut pt_buf = [0u8; MAX_DATAGRAM_PAYLOAD];
    let plaintext = &mut pt_buf[..pt_len];
    plaintext.copy_from_slice(&datagram[UDP_HEADER_LEN..UDP_HEADER_LEN + pt_len]);
    let tag = Tag::from_slice(&datagram[UDP_HEADER_LEN + pt_len..]);
    let nonce = make_nonce(lane_byte, seq);
    let aad = &datagram[..UDP_HEADER_LEN];

    cipher
        .decrypt_in_place_detached(&nonce, aad, plaintext, tag)
        .ok()?;

    if !replay.accept(seq) {
        return None;
    }

    Some((seq, plaintext.to_vec()))
}

/// Normalize a peer IP + UDP port to match the address family of our bound local `UdpSocket`
/// (handles IPv4-mapped IPv6 addresses on dual-stack sockets on Windows & macOS).
pub fn normalize_udp_target(
    local_udp_addr: SocketAddr,
    peer_ip: IpAddr,
    peer_udp_port: u16,
) -> Option<SocketAddr> {
    if peer_udp_port == 0 {
        return None;
    }
    match (local_udp_addr, peer_ip) {
        (SocketAddr::V6(_), IpAddr::V4(v4)) => {
            Some(SocketAddr::new(IpAddr::V6(v4.to_ipv6_mapped()), peer_udp_port))
        }
        (SocketAddr::V6(_), IpAddr::V6(v6)) => Some(SocketAddr::new(IpAddr::V6(v6), peer_udp_port)),
        (SocketAddr::V4(_), IpAddr::V4(v4)) => Some(SocketAddr::new(IpAddr::V4(v4), peer_udp_port)),
        (SocketAddr::V4(_), IpAddr::V6(v6)) => v6
            .to_ipv4_mapped()
            .map(|v4| SocketAddr::new(IpAddr::V4(v4), peer_udp_port)),
    }
}

/// Bind a `std::net::UdpSocket` matching the TCP listener's address and port (same port number!)
/// marked with DSCP EF (46) for low-latency input.
pub fn bind_udp_socket(
    tcp_local_addr: SocketAddr,
    bind_addr: Option<SocketAddr>,
) -> Result<UdpSocket, NetError> {
    let port = tcp_local_addr.port();

    if let Some(explicit) = bind_addr {
        let target = SocketAddr::new(explicit.ip(), port);
        match bind_udp_exact(target, DSCP_EF, 256 * 1024) {
            Ok(sock) => return Ok(sock),
            Err(err) => {
                tracing::warn!(%target, error = %err, "failed to bind UDP on exact TCP port; falling back to ephemeral UDP port");
                return bind_udp_exact(SocketAddr::new(explicit.ip(), 0), DSCP_EF, 256 * 1024);
            }
        }
    }

    if tcp_local_addr.is_ipv6() {
        let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
        if let Ok(sock) = bind_udp_dual_stack(v6_addr, DSCP_EF, 256 * 1024) {
            return Ok(sock);
        }
    }

    let v4_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
    match bind_udp_exact(v4_addr, DSCP_EF, 256 * 1024) {
        Ok(sock) => Ok(sock),
        Err(err) => {
            tracing::warn!(%v4_addr, error = %err, "failed to bind UDP on exact TCP port; falling back to ephemeral UDP port");
            bind_udp_exact(
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                DSCP_EF,
                256 * 1024,
            )
        }
    }
}

/// Bind an ephemeral TX-only UDP socket for [`DatagramLane::Audio`] marked with DSCP AF41 (34),
/// matching the address family of `main_local_addr` so audio never shares a send buffer with input.
fn bind_audio_tx_socket(main_local_addr: SocketAddr) -> Result<UdpSocket, NetError> {
    let mut addr = main_local_addr;
    addr.set_port(0);
    if addr.is_ipv6() && addr.ip().is_unspecified() {
        bind_udp_dual_stack(addr, DSCP_AF41, 128 * 1024)
    } else {
        bind_udp_exact(addr, DSCP_AF41, 128 * 1024)
    }
}

fn bind_udp_dual_stack(
    addr: SocketAddr,
    dscp: u8,
    buf_bytes: usize,
) -> Result<UdpSocket, NetError> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_only_v6(false)?;
    configure_udp_socket(&socket, true, dscp, buf_bytes);
    socket.bind(&SockAddr::from(addr))?;
    Ok(socket.into())
}

fn bind_udp_exact(addr: SocketAddr, dscp: u8, buf_bytes: usize) -> Result<UdpSocket, NetError> {
    let domain = match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    configure_udp_socket(&socket, addr.is_ipv6(), dscp, buf_bytes);
    socket.bind(&SockAddr::from(addr))?;
    Ok(socket.into())
}

fn configure_udp_socket(socket: &Socket, is_ipv6: bool, dscp: u8, buf_bytes: usize) {
    // Before the DSCP mark, so that the explicit mark is the last word on the IP header.
    if let Some(service) = crate::qos::ServiceType::for_udp_dscp(dscp) {
        crate::qos::set_socket_service_type(socket, service);
    }
    set_socket_dscp(socket, is_ipv6, dscp);
    let _ = socket.set_recv_buffer_size(buf_bytes);
    let _ = socket.set_send_buffer_size(buf_bytes);
}

/// Callback invoked directly on the high-priority `seam-udp-rx` thread when a valid `Motion`
/// datagram arrives.
pub type UdpMotionCallback = Arc<dyn Fn(HostId, Motion) + Send + Sync>;

/// Multipath: callback invoked on `seam-udp-rx` for a key, button or scroll event whose
/// datagram copy arrived before its copy in the TCP stream.
pub type UdpReliableCallback = Arc<dyn Fn(HostId, seam_proto::Message) + Send + Sync>;

/// Callback invoked on `seam-udp-rx` for every keepalive of a live peer, with its arrival time
/// minus the time its sender stamped on it, each on its own clock, in microseconds: the one-way
/// delay plus a constant. Keepalives flow only while the peer sends nothing else, so this is
/// the timing of the link while no motion crosses it.
pub type UdpKeepaliveCallback = Arc<dyn Fn(HostId, i64) + Send + Sync>;

/// Multipath: keep the list of this computer's addresses fresh without asking the system on a
/// hot thread. Plugging in a cable shows up here within a few seconds.
fn spawn_path_scanner(
    announce: Arc<RwLock<Vec<SocketAddr>>>,
    local_addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
) {
    let scan = move || -> Vec<SocketAddr> {
        // A socket bound to one address is reachable at that address only.
        if !local_addr.ip().is_unspecified() {
            return Vec::new();
        }
        multipath::local_path_addrs(local_addr.port())
            .into_iter()
            .filter(|a| local_addr.is_ipv6() || a.is_ipv4())
            .collect()
    };
    *announce.write().unwrap_or_else(|e| e.into_inner()) = scan();
    let _ = std::thread::Builder::new().name("seam-paths".into()).spawn(move || {
        let mut since_scan = Duration::ZERO;
        while !shutdown.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(200));
            since_scan += Duration::from_millis(200);
            if since_scan >= Duration::from_secs(5) {
                since_scan = Duration::ZERO;
                let addrs = scan();
                let mut current = announce.write().unwrap_or_else(|e| e.into_inner());
                if *current != addrs {
                    *current = addrs;
                }
            }
        }
    });
}

/// Bench pong sample delivered to an active `seam-cli bench` session.
#[derive(Debug, Clone, Copy)]
pub struct BenchPongSample {
    pub seq: u64,
    pub sent_us: u64,
    pub rx_at: Instant,
}

struct PendingAudioFrame {
    enqueued_at: Instant,
    deadline: Option<Instant>,
    payload: Vec<u8>,
}

/// Per-peer outgoing UDP handle (supports adaptive-rate motion coalescing, idle-only keepalives,
/// and a separate lower-priority [`DatagramLane::Audio`] queue).
pub struct UdpPeerTx {
    pub peer_id: HostId,
    pub conn_id: u64,
    target_addr: RwLock<Option<SocketAddr>>,
    announced_port: Option<u16>,
    tx_session_id: u32,
    tx_cipher: ChaCha20Poly1305,
    tx_seq: AtomicU64,
    audio_tx_seq: AtomicU64,
    conn_start: Instant,
    /// Oldest enqueue time and newest cumulative motion covered by the next datagram.
    pending_motion: Mutex<Option<(Instant, Motion)>>,
    pending_control: Mutex<Vec<UdpPacket>>,
    pending_audio: Mutex<VecDeque<PendingAudioFrame>>,
    /// The local AF41 TX socket was opened at channel startup.
    pub(crate) audio_available: bool,
    /// Last time `enqueue_motion` was called (for adaptive source-rate estimation).
    last_motion_enqueue: Mutex<Option<Instant>>,
    /// EWMA of inter-enqueue interval in microseconds (default 8000 µs = 125 Hz).
    enqueue_interval_ewma_us: AtomicU64,
    /// Last time a Motion datagram was actually transmitted on the wire.
    last_motion_tx: Mutex<Option<Instant>>,
    /// Last time ANY Input-lane UDP datagram was transmitted (keepalive only fires when idle).
    last_udp_tx: Mutex<Instant>,
    /// Cumulative outgoing UDP packets / wire payload bytes for bandwidth telemetry.
    tx_packets: AtomicU64,
    tx_bytes: AtomicU64,
    input_tx_bytes: AtomicU64,
    audio_tx_bytes: AtomicU64,
    metrics: Arc<PeerLinkMetrics>,
    /// Last authenticated input-lane arrival in milliseconds relative to connection start.
    /// u64::MAX means the peer has never reached this socket.
    last_input_rx_ms: AtomicU64,
    /// Wakes the peer's TCP ping task immediately when `local_udp_rx_seen` flips `false -> true`.
    pub local_udp_rx_notify: Arc<Notify>,
    /// Armed when a TCP heartbeat reports the input path missing; cleared by authenticated UDP.
    report_udp_recovery: AtomicBool,
    /// Whether the PEER has reported via TCP `Ping`/`Pong` that it received OUR UDP datagrams.
    pub peer_udp_rx_seen: Arc<AtomicBool>,
    pub udp_fallback: Arc<AtomicBool>,
    removed: AtomicBool,
    wake: Arc<(Mutex<bool>, Condvar)>,
    /// Multipath (all unused while the switch is off).
    pub(crate) multipath: bool,
    pub(crate) paths: Mutex<PathSet>,
    /// Further paths that answer probes right now. Updated by `seam-udp-tx`.
    live_paths: AtomicUsize,
    /// Numbering of key, button and scroll events in the TCP stream. Held locked by
    /// [`crate::PeerHandle::send`] while it queues such a message.
    pub(crate) reliable_tx: Mutex<ReliableTx>,
    /// Key datagrams waiting for `seam-udp-tx`.
    pending_reliable: Mutex<Vec<Vec<u8>>>,
    path_tx_seq: AtomicU64,
    /// Datagrams and bytes sent to further paths: the price of the copies.
    path_tx_packets: AtomicU64,
    path_tx_bytes: AtomicU64,
}

impl UdpPeerTx {
    /// Tests: the motion that would go out with the next datagram.
    #[cfg(feature = "test-links")]
    pub(crate) fn take_pending_motion(&self) -> Option<Motion> {
        self.pending_motion.lock().unwrap_or_else(|e| e.into_inner()).take().map(|(_, motion)| motion)
    }

    /// Further paths to this peer that answer probes right now. Zero while multipath is off,
    /// when the peer does not take part, or when it has no other address that works.
    #[inline]
    pub fn live_paths(&self) -> usize {
        self.live_paths.load(Ordering::Relaxed)
    }

    /// Datagrams and bytes sent to further paths so far.
    #[inline]
    pub fn path_tx_counters(&self) -> (u64, u64) {
        (
            self.path_tx_packets.load(Ordering::Relaxed),
            self.path_tx_bytes.load(Ordering::Relaxed),
        )
    }

    /// Multipath: queue a key datagram (see [`ReliableTx::queued`]) for every path.
    pub(crate) fn enqueue_reliable(&self, payload: Vec<u8>) {
        {
            let mut q = self.pending_reliable.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() < 256 {
                q.push(payload);
            }
        }
        self.signal_tx();
    }

    /// Multipath: send a path probe or its answer to `addr`.
    fn send_path_packet(
        &self,
        socket: &UdpSocket,
        kind: u8,
        token: u64,
        addr: SocketAddr,
        block_udp: bool,
    ) {
        if block_udp || self.removed.load(Ordering::Acquire) {
            return;
        }
        let Some(seq) = alloc_bounded_seq(&self.path_tx_seq) else {
            return;
        };
        let mut buf = [0u8; MAX_UDP_PACKET];
        let len =
            encrypt_path_packet(&self.tx_cipher, self.tx_session_id, seq, kind, token, &mut buf);
        if self.metrics.gauges.sent(Outbound::Probe, socket.send_to(&buf[..len], addr)) {
            self.record_path_tx(len);
        }
    }

    #[inline]
    fn record_path_tx(&self, len: usize) {
        self.path_tx_packets.fetch_add(1, Ordering::Relaxed);
        self.path_tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
    }

    /// Multipath: one input-lane datagram of `kind`, to the usual address and to `also`.
    fn send_payload(
        &self,
        socket: &UdpSocket,
        kind: u8,
        payload: &[u8],
        also: &[SocketAddr],
        block_udp: bool,
    ) {
        if block_udp || self.removed.load(Ordering::Acquire) {
            return;
        }
        let target = *self.target_addr.read().unwrap_or_else(|e| e.into_inner());
        let (Some(addr), Some(seq)) = (target, self.next_seq()) else {
            return;
        };
        let mut buf = [0u8; MAX_UDP_PACKET];
        let Some(len) =
            encrypt_input_payload(&self.tx_cipher, self.tx_session_id, seq, kind, payload, &mut buf)
        else {
            return;
        };
        if note_payload_send(&self.metrics.gauges, kind, socket.send_to(&buf[..len], addr)) {
            self.record_tx(len, Instant::now());
        } else {
            self.metrics.record_tx_drop();
        }
        for extra in also {
            if note_payload_send(&self.metrics.gauges, kind, socket.send_to(&buf[..len], *extra)) {
                self.record_path_tx(len);
            }
        }
    }

    /// Coalescing non-blocking motion enqueue: overwrites any unsent pending `Motion` (latest
    /// `cum_dx/cum_dy` wins!), updates the adaptive source-rate estimator, and wakes `seam-udp-tx`.
    #[inline]
    pub fn enqueue_motion(&self, motion: Motion) {
        let now = Instant::now();
        {
            let mut last = self
                .last_motion_enqueue
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = *last {
                let dt_us = now.saturating_duration_since(prev).as_micros() as u64;
                if dt_us > 0 && dt_us < 50_000 {
                    let prev_ewma = self.enqueue_interval_ewma_us.load(Ordering::Relaxed);
                    let next = (prev_ewma * 3 + dt_us) / 4;
                    self.enqueue_interval_ewma_us.store(next.max(250), Ordering::Relaxed);
                }
            }
            *last = Some(now);
        }
        {
            let mut slot = self.pending_motion.lock().unwrap_or_else(|e| e.into_inner());
            slot.get_or_insert((now, motion)).1 = motion;
        }
        self.signal_tx();
    }

    /// Compute the adaptive motion send pacing interval based on the observed source mouse rate.
    ///
    /// - Low- and medium-rate sources: 2 ms (already elapsed for a typical isolated event).
    /// - High-rate sources (≥ ~400 Hz, e.g. 1000 Hz gaming mice): 3 ms nominal, shortened when the oldest
    ///   pending delta reaches its hold limit.
    #[inline]
    pub(crate) fn adaptive_motion_pace(&self) -> Duration {
        let ewma_us = self.enqueue_interval_ewma_us.load(Ordering::Relaxed);
        if ewma_us <= 2_500 {
            MOTION_PACE_HIGH_RATE
        } else {
            MOTION_PACE_MED_RATE
        }
    }

    /// Enqueue a `BenchPing` or `BenchPong` packet for immediate transmission.
    #[inline]
    pub fn enqueue_control(&self, pkt: UdpPacket) {
        {
            let mut q = self
                .pending_control
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if q.len() < 1024 {
                q.push(pkt);
            }
        }
        self.signal_tx();
    }

    /// Enqueue a lower-priority lane datagram (currently [`DatagramLane::Audio`]) for encrypted
    /// UDP transmission over the dedicated DSCP AF41 socket without sharing a queue with input.
    pub fn send_datagram(&self, lane: DatagramLane, payload: &[u8]) -> Result<(), NetError> {
        match lane {
            DatagramLane::Audio => self.enqueue_audio(payload),
        }
    }

    /// Enqueue a lower-priority [`DatagramLane::Audio`] payload for encrypted UDP transmission.
    ///
    /// Uses a bounded queue (drops oldest frame if full so real-time audio stays fresh) and never
    /// blocks or shares a queue with input motion.
    pub fn enqueue_audio(&self, payload: &[u8]) -> Result<(), NetError> {
        self.enqueue_audio_before(payload, None)
    }

    pub(crate) fn enqueue_audio_before(
        &self,
        payload: &[u8],
        deadline: Option<Instant>,
    ) -> Result<(), NetError> {
        if self.removed.load(Ordering::Acquire) {
            return Err(NetError::NotConnected(self.peer_id));
        }
        if !self.audio_available || !self.is_udp_active() {
            return Err(NetError::UdpUnavailable);
        }
        if payload.is_empty() || payload.len() > MAX_AUDIO_DATAGRAM_PAYLOAD {
            return Err(NetError::FrameTooLarge {
                len: payload.len(),
                max: MAX_AUDIO_DATAGRAM_PAYLOAD,
            });
        }
        {
            let mut q = self.pending_audio.lock().unwrap_or_else(|e| e.into_inner());
            if q.len() >= MAX_PENDING_AUDIO_PER_PEER {
                q.pop_front();
                self.metrics.record_tx_drop();
            }
            q.push_back(PendingAudioFrame {
                enqueued_at: Instant::now(),
                deadline,
                payload: payload.to_vec(),
            });
        }
        self.signal_tx();
        Ok(())
    }

    /// Cumulative outgoing UDP `(packets, bytes)` transmitted to this peer.
    #[inline]
    pub fn tx_counters(&self) -> (u64, u64) {
        (
            self.tx_packets.load(Ordering::Relaxed),
            self.tx_bytes.load(Ordering::Relaxed),
        )
    }

    /// Cumulative outgoing UDP `(input_bytes, audio_bytes)` transmitted to this peer.
    #[inline]
    pub fn tx_channel_bytes(&self) -> (u64, u64) {
        (
            self.input_tx_bytes.load(Ordering::Relaxed),
            self.audio_tx_bytes.load(Ordering::Relaxed),
        )
    }

    /// Whether WE have received authenticated UDP datagrams from this peer.
    #[inline]
    pub fn is_local_udp_rx_seen(&self, timeout: Duration) -> bool {
        let last = self.last_input_rx_ms.load(Ordering::Acquire);
        let fresh = last != u64::MAX
            && (self.conn_start.elapsed().as_millis() as u64).saturating_sub(last)
                < timeout.as_millis() as u64;
        if !fresh {
            self.report_udp_recovery.store(true, Ordering::Release);
        }
        fresh
    }

    /// The first authenticated traffic after a silent period immediately probes the input path.
    /// Audio also feeds liveness, but its ephemeral source port is never an input destination.
    pub(crate) fn record_inbound(&self, last_rx_ms: &AtomicU64, elapsed: Duration) {
        let ms = elapsed.as_millis() as u64;
        let last = last_rx_ms.fetch_max(ms, Ordering::Relaxed);
        if ms.saturating_sub(last) >= PATH_PROBE_DELAY.as_millis() as u64 {
            self.enqueue_control(UdpPacket::Keepalive { t_us: elapsed.as_micros() as u64 });
        }
    }

    /// Whether the PEER has confirmed receiving OUR UDP datagrams (via TCP Ping/Pong).
    #[inline]
    pub fn is_peer_udp_rx_seen(&self) -> bool {
        self.peer_udp_rx_seen.load(Ordering::Acquire)
    }

    /// Record the peer's reported `udp_rx_seen` from a TCP `Ping` or `Pong`.
    /// When the peer confirms receiving our UDP, TCP fallback is cleared automatically.
    #[inline]
    pub fn set_peer_udp_rx_seen(&self, seen: bool) {
        let was_seen = self.peer_udp_rx_seen.swap(seen, Ordering::AcqRel);
        if seen || was_seen {
            self.udp_fallback.store(!seen, Ordering::Release);
            self.observe_transport();
        }
    }

    #[inline]
    pub fn is_fallback_active(&self) -> bool {
        self.udp_fallback.load(Ordering::Acquire)
    }

    #[inline]
    pub fn set_fallback_active(&self, fallback: bool) {
        self.udp_fallback.store(fallback, Ordering::Release);
        self.observe_transport();
    }

    fn observe_transport(&self) {
        // Timestamp before reading so a paused heartbeat cannot supersede a later fallback stamp.
        let at = Instant::now();
        let state = if self.is_udp_active() { 1 } else if self.is_fallback_active() { 2 } else { 0 };
        #[cfg(test)]
        if let Some(hook) = tests::AFTER_TRANSPORT_READ.take() {
            hook(self);
        }
        self.metrics.gauges.transport(state, at);
    }

    /// Returns `true` when the peer has confirmed receiving our UDP datagrams and TCP fallback
    /// is not active.
    #[inline]
    pub fn is_udp_active(&self) -> bool {
        self.is_peer_udp_rx_seen() && !self.is_fallback_active()
    }

    /// Allocate the next monotonic 48-bit ChaCha20-Poly1305 sequence number for Input lane,
    /// refusing to wrap near `MAX_UDP_SEQ` so an AEAD nonce can never be reused.
    #[inline]
    fn next_seq(&self) -> Option<u64> {
        alloc_bounded_seq(&self.tx_seq)
    }

    /// Allocate the next monotonic 48-bit ChaCha20-Poly1305 sequence number for Audio lane.
    #[inline]
    fn next_audio_seq(&self) -> Option<u64> {
        alloc_bounded_seq(&self.audio_tx_seq)
    }

    #[inline]
    fn record_tx(&self, len: usize, now: Instant) {
        self.tx_packets.fetch_add(1, Ordering::Relaxed);
        self.tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
        self.input_tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
        let mut last = self.last_udp_tx.lock().unwrap_or_else(|e| e.into_inner());
        *last = (*last).max(now);
    }

    #[inline]
    fn signal_tx(&self) {
        let (lock, cv) = &*self.wake;
        let mut dirty = lock.lock().unwrap_or_else(|e| e.into_inner());
        *dirty = true;
        cv.notify_one();
    }

    fn send_immediate(&self, socket: &UdpSocket, pkt: &UdpPacket, block_udp: bool) {
        if block_udp || self.removed.load(Ordering::Acquire) {
            return;
        }
        let target = *self.target_addr.read().unwrap_or_else(|e| e.into_inner());
        let Some(addr) = target else {
            return;
        };
        let Some(seq) = self.next_seq() else {
            return;
        };
        let mut buf = [0u8; MAX_UDP_PACKET];
        let len = encrypt_udp_packet(&self.tx_cipher, self.tx_session_id, seq, pkt, &mut buf);
        let kind = match pkt {
            UdpPacket::Keepalive { .. } => Outbound::Keepalive,
            UdpPacket::Motion(_) => Outbound::Motion,
            _ => Outbound::Probe,
        };
        if self.metrics.gauges.sent(kind, socket.send_to(&buf[..len], addr)) {
            self.record_tx(len, Instant::now());
        } else {
            self.metrics.record_tx_drop();
        }
    }

    fn send_audio_immediate(
        &self,
        audio_socket: &UdpSocket,
        payload: &[u8],
        block_udp: bool,
        deadline: Option<Instant>,
    ) {
        if block_udp || self.removed.load(Ordering::Acquire) {
            return;
        }
        let target = *self.target_addr.read().unwrap_or_else(|e| e.into_inner());
        let Some(addr) = target else {
            return;
        };
        let Some(seq) = self.next_audio_seq() else {
            return;
        };
        let mut buf = [0u8; MAX_UDP_PACKET];
        let Some(len) = encrypt_lane_datagram(
            &self.tx_cipher,
            self.tx_session_id,
            DatagramLane::Audio,
            seq,
            payload,
            &mut buf,
        ) else {
            return;
        };
        if deadline.is_some_and(|d| Instant::now() >= d) {
            self.metrics.record_tx_drop();
            return;
        }
        if audio_socket.send_to(&buf[..len], addr).is_ok() {
            // Audio uses a different socket. Keep probing the input lane during playback.
            self.tx_packets.fetch_add(1, Ordering::Relaxed);
            self.tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
            self.audio_tx_bytes.fetch_add(len as u64, Ordering::Relaxed);
        } else {
            self.metrics.record_tx_drop();
        }
    }
}

#[inline]
fn alloc_bounded_seq(counter: &AtomicU64) -> Option<u64> {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        if cur >= MAX_UDP_SEQ {
            return None;
        }
        match counter.compare_exchange_weak(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Some(cur),
            Err(actual) => cur = actual,
        }
    }
}

/// Delay until the next idle keepalive. Reserve its slot even if the send later fails.
fn keepalive_wait(last_tx: &mut Instant, now: Instant, interval: Duration) -> Duration {
    let wait = interval.saturating_sub(now.saturating_duration_since(*last_tx));
    if wait.is_zero() {
        *last_tx = now;
    }
    wait
}

/// Token-bucket rate limiter for `UdpPacket::BenchPing` echoes on high-priority `seam-udp-rx`
/// (allows up to 2,000 probes/sec with a 64-probe burst so 1000 Hz `seam-cli bench` has zero
/// drops while preventing CPU/UDP reflection abuse from a malicious peer).
struct BenchPingLimiter {
    tokens: f64,
    last_refill: Instant,
}

impl BenchPingLimiter {
    const RATE_PER_SEC: f64 = 2000.0;
    const BURST: f64 = 64.0;

    fn new(now: Instant) -> Self {
        Self {
            tokens: Self::BURST,
            last_refill: now,
        }
    }

    fn allow(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last_refill).as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + dt * Self::RATE_PER_SEC).min(Self::BURST);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// Per-peer incoming UDP decryption, per-lane replay protection, loss estimation, and jitter state.
pub struct UdpPeerRx {
    pub peer_id: HostId,
    pub conn_id: u64,
    expected_peer_ip: IpAddr,
    rx_cipher: ChaCha20Poly1305,
    replay: Mutex<ReplayWindow>,
    audio_replay: Mutex<ReplayWindow>,
    jitter: Mutex<MotionJitterTracker>,
    loss_tracker: Mutex<PacketLossTracker>,
    udp_rtt: Mutex<RingRecorder>,
    rx_packets: AtomicU64,
    rx_bytes: AtomicU64,
    input_lost_total: AtomicU64,
    audio_lost_total: AtomicU64,
    audio_rx_bytes: AtomicU64,
    metrics: Arc<PeerLinkMetrics>,
    bench_tx: Mutex<Option<flume::Sender<BenchPongSample>>>,
    bench_ping_rl: Mutex<BenchPingLimiter>,
    tx_peer: Arc<UdpPeerTx>,
    last_rx_ms: Arc<AtomicU64>,
    conn_start: Instant,
    alive: Arc<Mutex<bool>>,
    /// Multipath: merges key datagrams with the TCP stream. Locked by the stream's reader
    /// while it hands an input message on, and by `seam-udp-rx` for a key datagram.
    pub(crate) reliable_rx: Mutex<ReliableRx>,
    path_replay: Mutex<ReplayWindow>,
}

/// The two halves of a peer's UDP session. The last argument is what it shares with the socket:
/// whether audio and multipath are on, and what wakes the sender thread.
#[allow(clippy::too_many_arguments)]
fn peer_pair(
    peer_id: HostId,
    conn_id: u64,
    keys: UdpSessionKeys,
    expected_peer_ip: IpAddr,
    target_addr: Option<SocketAddr>,
    conn_start: Instant,
    last_rx_ms: Arc<AtomicU64>,
    alive: Arc<Mutex<bool>>,
    metrics: Arc<PeerLinkMetrics>,
    (audio_available, multipath, wake): (bool, bool, Arc<(Mutex<bool>, Condvar)>),
) -> (Arc<UdpPeerTx>, Arc<UdpPeerRx>) {
    let expected_peer_ip = IpBackoffTracker::normalize_ip(expected_peer_ip);
    let local_udp_rx_notify = Arc::new(Notify::new());
    let peer_udp_rx_seen = Arc::new(AtomicBool::new(false));
    let udp_fallback = Arc::new(AtomicBool::new(false));
    let tx_cipher = ChaCha20Poly1305::new_from_slice(&keys.tx_key).expect("32-byte key");
    let rx_cipher = ChaCha20Poly1305::new_from_slice(&keys.rx_key).expect("32-byte key");

    // Force an immediate initial keepalive by back-dating `last_udp_tx`.
    let initial_ka = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(Instant::now);

    if target_addr.is_some() {
        metrics.gauges.port_changed(false);
    }
    let peer_tx = Arc::new(UdpPeerTx {
        peer_id,
        conn_id,
        announced_port: target_addr.map(|a| a.port()),
        target_addr: RwLock::new(target_addr),
        tx_session_id: keys.tx_session_id,
        tx_cipher,
        tx_seq: AtomicU64::new(1),
        audio_tx_seq: AtomicU64::new(1),
        conn_start,
        pending_motion: Mutex::new(None),
        pending_control: Mutex::new(Vec::new()),
        pending_audio: Mutex::new(VecDeque::new()),
        audio_available,
        last_motion_enqueue: Mutex::new(None),
        enqueue_interval_ewma_us: AtomicU64::new(8_000),
        last_motion_tx: Mutex::new(None),
        last_udp_tx: Mutex::new(initial_ka),
        tx_packets: AtomicU64::new(0),
        tx_bytes: AtomicU64::new(0),
        input_tx_bytes: AtomicU64::new(0),
        audio_tx_bytes: AtomicU64::new(0),
        metrics: Arc::clone(&metrics),
        last_input_rx_ms: AtomicU64::new(u64::MAX),
        local_udp_rx_notify,
        report_udp_recovery: AtomicBool::new(true),
        peer_udp_rx_seen,
        udp_fallback,
        removed: AtomicBool::new(false),
        wake,
        multipath,
        paths: Mutex::new(PathSet::default()),
        live_paths: AtomicUsize::new(0),
        reliable_tx: Mutex::new(ReliableTx::default()),
        pending_reliable: Mutex::new(Vec::new()),
        path_tx_seq: AtomicU64::new(1),
        path_tx_packets: AtomicU64::new(0),
        path_tx_bytes: AtomicU64::new(0),
    });

    let peer_rx = Arc::new(UdpPeerRx {
        peer_id,
        conn_id,
        expected_peer_ip,
        rx_cipher,
        replay: Mutex::new(ReplayWindow::new()),
        audio_replay: Mutex::new(ReplayWindow::new()),
        jitter: Mutex::new(MotionJitterTracker::new()),
        loss_tracker: Mutex::new(PacketLossTracker::new()),
        udp_rtt: Mutex::new(RingRecorder::default()),
        rx_packets: AtomicU64::new(0),
        rx_bytes: AtomicU64::new(0),
        input_lost_total: AtomicU64::new(0),
        audio_lost_total: AtomicU64::new(0),
        audio_rx_bytes: AtomicU64::new(0),
        metrics,
        bench_tx: Mutex::new(None),
        bench_ping_rl: Mutex::new(BenchPingLimiter::new(Instant::now())),
        tx_peer: Arc::clone(&peer_tx),
        last_rx_ms,
        conn_start,
        alive,
        reliable_rx: Mutex::new(ReliableRx::default()),
        path_replay: Mutex::new(ReplayWindow::new()),
    });
    (peer_tx, peer_rx)
}

/// Tests: the two halves of a session that belongs to no socket.
#[cfg(any(test, feature = "test-links"))]
pub(crate) fn unconnected_pair(
    peer_id: HostId,
    conn_id: u64,
    metrics: Arc<PeerLinkMetrics>,
) -> (Arc<UdpPeerTx>, Arc<UdpPeerRx>) {
    let keys = UdpSessionKeys { tx_session_id: 1, tx_key: [1; 32], rx_session_id: 2, rx_key: [2; 32] };
    peer_pair(
        peer_id,
        conn_id,
        keys,
        IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        None,
        Instant::now(),
        Arc::default(),
        Arc::new(Mutex::new(true)),
        metrics,
        (false, false, Arc::default()),
    )
}

impl UdpPeerRx {
    /// Whether this node runs the multipath prototype.
    #[inline]
    pub(crate) fn multipath(&self) -> bool {
        self.tx_peer.multipath
    }

    pub fn motion_stats(&self) -> MotionStatsSnapshot {
        self.jitter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshot()
    }

    pub fn loss_pct(&self) -> f64 {
        self.loss_tracker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .loss_pct()
    }

    /// Cumulative incoming authenticated UDP `(packets, bytes)` received from this peer.
    #[inline]
    pub fn rx_counters(&self) -> (u64, u64) {
        (
            self.rx_packets.load(Ordering::Relaxed),
            self.rx_bytes.load(Ordering::Relaxed),
        )
    }

    /// Cumulative authenticated audio-lane wire bytes received from this peer.
    #[inline]
    pub fn rx_audio_bytes(&self) -> u64 {
        self.audio_rx_bytes.load(Ordering::Relaxed)
    }

    /// Cumulative lost UDP packets across input and audio lanes (sequence-number gaps).
    #[inline]
    pub fn udp_lost_packets(&self) -> u64 {
        self.input_lost_total
            .load(Ordering::Relaxed)
            .saturating_add(self.audio_lost_total.load(Ordering::Relaxed))
    }

    pub fn set_bench_sink(&self, sink: Option<flume::Sender<BenchPongSample>>) {
        *self.bench_tx.lock().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    pub fn record_rtt_us(&self, rtt_us: u64) {
        self.udp_rtt
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record_us(rtt_us);
    }
}

struct FaultRng {
    state: u64,
}

impl FaultRng {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    #[inline]
    fn next_u64(&mut self) -> u64 {
        // xorshift64*
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    #[inline]
    fn should_drop(&mut self, percent: u8) -> bool {
        if percent == 0 {
            return false;
        }
        if percent >= 100 {
            return true;
        }
        (self.next_u64() % 100) < u64::from(percent)
    }
}

#[derive(Default)]
struct TxWakes {
    pace: AtomicU64,
    keepalive: AtomicU64,
    other: AtomicU64,
    result: AtomicI32,
    class: AtomicU64,
    policy: AtomicU64,
    slice: AtomicU64,
}

#[derive(Clone, Copy, PartialEq)]
enum Deadline { Pace, Keepalive, Other }

impl TxWakes {
    fn peak(&self, deadline: Deadline) -> &AtomicU64 {
        match deadline {
            Deadline::Pace => &self.pace,
            Deadline::Keepalive => &self.keepalive,
            Deadline::Other => &self.other,
        }
    }

    fn drain(&self) -> crate::LinkTelemetry {
        let pace = self.pace.swap(0, Ordering::Relaxed);
        let keepalive = self.keepalive.swap(0, Ordering::Relaxed);
        crate::LinkTelemetry {
            udp_tx_late_max_us: pace.max(keepalive).max(self.other.swap(0, Ordering::Relaxed)),
            udp_pace_late_us: pace,
            udp_keepalive_late_us: keepalive,
            udp_qos_result: self.result.load(Ordering::Relaxed),
            udp_qos_class: self.class.load(Ordering::Relaxed),
            udp_latency_policy: self.policy.load(Ordering::Relaxed),
            udp_pace_slice_us: self.slice.load(Ordering::Relaxed),
            ..Default::default()
        }
    }
}

/// Shared UDP transport owned by [`crate::NetNode`]: runs dedicated high-priority `seam-udp-tx`
/// and `seam-udp-rx` OS threads completely outside Tokio.
pub struct UdpChannel {
    local_addr: SocketAddr,
    rx_table: Arc<RwLock<HashMap<u32, Arc<UdpPeerRx>>>>,
    tx_peers: Arc<Mutex<Vec<Arc<UdpPeerTx>>>>,
    tx_peers_gen: Arc<AtomicU64>,
    datagram_handler: Arc<RwLock<Option<DatagramHandler>>>,
    default_datagram_handler: Option<DatagramHandler>,
    keepalive_handler: Arc<RwLock<Option<UdpKeepaliveCallback>>>,
    audio_available: bool,
    multipath: bool,
    tx_wakes: Arc<TxWakes>,
    rx_busy_max_us: Arc<AtomicU64>,
    unassigned: Arc<AtomicU64>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    tx_thread: Mutex<Option<JoinHandle<()>>>,
    rx_thread: Mutex<Option<JoinHandle<()>>>,
}

type TimedMotion = Arc<dyn Fn(HostId, Motion, Option<crate::gauges::Receipt>) + Send + Sync>;
pub(crate) type TimedReliable = Arc<dyn Fn(HostId, seam_proto::Message, Option<crate::gauges::Receipt>) + Send + Sync>;

impl UdpChannel {
    pub fn start(
        tcp_local_addr: SocketAddr,
        bind_addr: Option<SocketAddr>,
        keepalive_interval: Duration,
        fault: UdpFaultConfig,
        on_motion: UdpMotionCallback,
        on_reliable: Option<UdpReliableCallback>,
        default_datagram_handler: Option<DatagramHandler>,
    ) -> Result<Self, NetError> {
        Self::start_timed(tcp_local_addr, bind_addr, keepalive_interval, fault,
            Arc::new(move |from, m, _| on_motion(from, m)),
            on_reliable.map(|cb| Arc::new(move |from, m, _| cb(from, m)) as TimedReliable),
            default_datagram_handler)
    }

    pub(crate) fn start_timed(
        tcp_local_addr: SocketAddr,
        bind_addr: Option<SocketAddr>,
        keepalive_interval: Duration,
        fault: UdpFaultConfig,
        on_motion: TimedMotion,
        on_reliable: Option<TimedReliable>,
        default_datagram_handler: Option<DatagramHandler>,
    ) -> Result<Self, NetError> {
        let rx_socket = bind_udp_socket(tcp_local_addr, bind_addr)?;
        let local_addr = rx_socket.local_addr()?;
        let multipath = fault.multipath.is_enabled();
        let tx_socket = rx_socket.try_clone()?;
        let audio_tx_socket = bind_audio_tx_socket(local_addr)
            .and_then(|socket| {
                socket.set_nonblocking(true)?;
                Ok(socket)
            })
            .map_err(|err| tracing::warn!(error = %err, "audio UDP socket unavailable"))
            .ok();
        let audio_available = audio_tx_socket.is_some();
        // Short timeout on rx_socket as a belt-and-suspenders shutdown fallback in addition to
        // sending a loopback wakeup datagram.
        let _ = rx_socket.set_read_timeout(Some(Duration::from_millis(200)));

        let rx_table: Arc<RwLock<HashMap<u32, Arc<UdpPeerRx>>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let tx_peers: Arc<Mutex<Vec<Arc<UdpPeerTx>>>> = Arc::new(Mutex::new(Vec::new()));
        let tx_peers_gen = Arc::new(AtomicU64::new(0));
        let datagram_handler: Arc<RwLock<Option<DatagramHandler>>> =
            Arc::new(RwLock::new(default_datagram_handler.clone()));
        let wake = Arc::new((Mutex::new(false), Condvar::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let tx_wakes = Arc::new(TxWakes::default());
        let rx_busy_max_us = Arc::new(AtomicU64::new(0));
        // Multipath: the addresses this computer tells its peers about.
        let announce: Arc<RwLock<Vec<SocketAddr>>> = Arc::new(RwLock::new(Vec::new()));
        if multipath {
            match fault.multipath.announce {
                Some(addr) => *announce.write().unwrap_or_else(|e| e.into_inner()) = vec![addr],
                None => spawn_path_scanner(Arc::clone(&announce), local_addr, Arc::clone(&shutdown)),
            }
        }

        // Spawn dedicated high-priority UDP TX thread (adaptive coalesced motion + idle-only
        // keepalives + lower-priority audio lane).
        let tx_peers_c = Arc::clone(&tx_peers);
        let tx_peers_gen_c = Arc::clone(&tx_peers_gen);
        let tx_wake_c = Arc::clone(&wake);
        let tx_shutdown_c = Arc::clone(&shutdown);
        let tx_late_c = Arc::clone(&tx_wakes);
        let tx_thread = std::thread::Builder::new()
            .name("seam-udp-tx".into())
            .spawn(move || {
                let priority = UdpThreadPriority::acquire();
                tx_late_c.result.store(priority.result, Ordering::Relaxed);
                #[cfg(target_os = "macos")]
                {
                    let (class, policy) = crate::priority::mac_tx_policy();
                    tx_late_c.class.store(class, Ordering::Relaxed);
                    tx_late_c.policy.store(policy, Ordering::Relaxed);
                    if std::env::var("SEAM_MAC_PACE_SLICE").as_deref() == Ok("on") {
                        tx_late_c.slice.store(200, Ordering::Relaxed);
                    }
                }
                udp_tx_loop(
                    tx_socket,
                    audio_tx_socket,
                    tx_peers_c,
                    tx_peers_gen_c,
                    tx_wake_c,
                    tx_shutdown_c,
                    tx_late_c,
                    keepalive_interval,
                    fault,
                    multipath.then_some(announce),
                );
            })
            .map_err(NetError::Io)?;

        // Spawn dedicated high-priority UDP RX thread (zero Tokio hops!).
        let rx_table_c = Arc::clone(&rx_table);
        let rx_shutdown_c = Arc::clone(&shutdown);
        let rx_dg_handler = Arc::clone(&datagram_handler);
        let keepalive_handler: Arc<RwLock<Option<UdpKeepaliveCallback>>> = Arc::default();
        let rx_keepalive_handler = Arc::clone(&keepalive_handler);
        let rx_busy_c = Arc::clone(&rx_busy_max_us);
        let unassigned = Arc::new(AtomicU64::new(0));
        let unassigned_c = Arc::clone(&unassigned);
        let rx_thread = std::thread::Builder::new()
            .name("seam-udp-rx".into())
            .spawn(move || {
                let _priority = UdpThreadPriority::acquire();
                udp_rx_loop(
                    rx_socket,
                    rx_table_c,
                    rx_shutdown_c,
                    fault.block_udp,
                    on_motion,
                    rx_dg_handler,
                    rx_busy_c,
                    unassigned_c,
                    multipath,
                    on_reliable,
                    rx_keepalive_handler,
                );
            })
            .map_err(NetError::Io)?;

        Ok(Self {
            local_addr,
            rx_table,
            tx_peers,
            tx_peers_gen,
            datagram_handler,
            default_datagram_handler,
            keepalive_handler,
            audio_available,
            multipath,
            tx_wakes,
            rx_busy_max_us,
            unassigned,
            wake,
            shutdown,
            tx_thread: Mutex::new(Some(tx_thread)),
            rx_thread: Mutex::new(Some(rx_thread)),
        })
    }

    #[inline]
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[inline]
    pub fn local_port(&self) -> u16 {
        #[cfg(feature = "input-bench")]
        if self.local_addr.ip().is_loopback() {
            let port = input_trace::LOOPBACK_RELAY_PORT.load(Ordering::Relaxed);
            if port != 0 {
                return port;
            }
        }
        self.local_addr.port()
    }

    /// Longest overshoot of a timed `seam-udp-tx` sleep and longest `seam-udp-rx` handling time
    /// of one datagram, in microseconds, since the previous call. Resets both peaks.
    #[inline]
    pub(crate) fn take_loop_telemetry(&self) -> crate::LinkTelemetry {
        crate::LinkTelemetry {
            udp_rx_busy_max_us: self.rx_busy_max_us.swap(0, Ordering::Relaxed),
            ..self.tx_wakes.drain()
        }
    }

    pub(crate) fn take_unassigned(&self) -> i64 {
        self.unassigned.swap(0, Ordering::Relaxed) as i64
    }

    pub fn take_loop_peaks_us(&self) -> (u64, u64) {
        let sample = self.take_loop_telemetry();
        (sample.udp_tx_late_max_us, sample.udp_rx_busy_max_us)
    }

    /// Install or replace the live callback for non-input lane datagrams (e.g. [`DatagramLane::Audio`]).
    pub fn set_datagram_handler(&self, handler: Option<DatagramHandler>) {
        *self
            .datagram_handler
            .write()
            .unwrap_or_else(|e| e.into_inner()) = handler.or_else(|| self.default_datagram_handler.clone());
    }

    /// Install the callback for the timing of incoming keepalives ([`UdpKeepaliveCallback`]).
    pub fn set_keepalive_handler(&self, handler: Option<UdpKeepaliveCallback>) {
        *self.keepalive_handler.write().unwrap_or_else(|e| e.into_inner()) = handler;
    }

    /// Register a newly authenticated peer link on the UDP channel and trigger an immediate
    /// initial keepalive so UDP reachability confirms within ~1 ms on LAN.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_peer(
        &self,
        peer_id: HostId,
        conn_id: u64,
        keys: UdpSessionKeys,
        expected_peer_ip: IpAddr,
        target_addr: Option<SocketAddr>,
        conn_start: Instant,
        last_rx_ms: Arc<AtomicU64>,
        alive: Arc<Mutex<bool>>,
        metrics: Arc<PeerLinkMetrics>,
    ) -> Result<(Arc<UdpPeerTx>, Arc<UdpPeerRx>), NetError> {
        let rx_session_id = keys.rx_session_id;
        let (peer_tx, peer_rx) = peer_pair(
            peer_id,
            conn_id,
            keys,
            expected_peer_ip,
            target_addr,
            conn_start,
            last_rx_ms,
            alive,
            metrics,
            (self.audio_available, self.multipath, Arc::clone(&self.wake)),
        );

        {
            let mut tbl = self.rx_table.write().unwrap_or_else(|e| e.into_inner());
            // Retry the handshake on an ID collision to preserve the existing peer's session.
            if tbl.contains_key(&rx_session_id) {
                return Err(NetError::PeerRejected("UDP session ID already in use".into()));
            }
            tbl.insert(rx_session_id, Arc::clone(&peer_rx));
        }
        {
            let mut list = self.tx_peers.lock().unwrap_or_else(|e| e.into_inner());
            list.push(Arc::clone(&peer_tx));
            self.tx_peers_gen.fetch_add(1, Ordering::Release);
        }
        peer_tx.signal_tx();

        Ok((peer_tx, peer_rx))
    }

    /// Sessions registered for receiving plus peers registered for sending. For leak tests.
    pub(crate) fn session_count(&self) -> usize {
        self.rx_table.read().unwrap_or_else(|e| e.into_inner()).len()
            + self.tx_peers.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Unregister a dying or replaced peer link so stale datagrams are immediately rejected.
    pub fn unregister_peer(&self, rx_session_id: u32, peer_tx: &UdpPeerTx) {
        peer_tx.removed.store(true, Ordering::Release);
        {
            let mut tbl = self.rx_table.write().unwrap_or_else(|e| e.into_inner());
            if tbl.get(&rx_session_id).is_some_and(|rx| rx.conn_id == peer_tx.conn_id) {
                tbl.remove(&rx_session_id);
            }
        }
        {
            let mut list = self.tx_peers.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|p| p.conn_id != peer_tx.conn_id);
            self.tx_peers_gen.fetch_add(1, Ordering::Release);
        }
    }

    pub fn shutdown(&self) {
        if self.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let (lock, cv) = &*self.wake;
            let mut dirty = lock.lock().unwrap_or_else(|e| e.into_inner());
            *dirty = true;
            cv.notify_all();
        }
        // Poke our own UDP socket so blocking `recv_from` wakes up immediately.
        let poke_addr = match self.local_addr {
            SocketAddr::V4(v4) => {
                let ip = if v4.ip().is_unspecified() {
                    Ipv4Addr::LOCALHOST
                } else {
                    *v4.ip()
                };
                SocketAddr::new(IpAddr::V4(ip), v4.port())
            }
            SocketAddr::V6(v6) => {
                let ip = if v6.ip().is_unspecified() {
                    Ipv6Addr::LOCALHOST
                } else {
                    *v6.ip()
                };
                SocketAddr::new(IpAddr::V6(ip), v6.port())
            }
        };
        if let Ok(sock) = UdpSocket::bind(match poke_addr {
            SocketAddr::V4(_) => "127.0.0.1:0",
            SocketAddr::V6(_) => "[::1]:0",
        }) {
            let _ = sock.send_to(&[0u8], poke_addr);
        }

        if let Some(h) = self
            .tx_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
        if let Some(h) = self
            .rx_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = h.join();
        }
    }
}

impl Drop for UdpChannel {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn udp_tx_loop(
    socket: UdpSocket,
    audio_socket: Option<UdpSocket>,
    tx_peers: Arc<Mutex<Vec<Arc<UdpPeerTx>>>>,
    tx_peers_gen: Arc<AtomicU64>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    shutdown: Arc<AtomicBool>,
    tx_wakes: Arc<TxWakes>,
    keepalive_interval: Duration,
    fault: UdpFaultConfig,
    // Multipath: this computer's further addresses. `None` while the switch is off.
    announce: Option<Arc<RwLock<Vec<SocketAddr>>>>,
) {
    // Multipath scratch space, reused for every peer.
    let mut live_paths: Vec<SocketAddr> = Vec::new();
    let mut probes: Vec<(SocketAddr, u64)> = Vec::new();
    let mut rng = FaultRng::new(fault.seed);
    let mut cached_gen = u64::MAX;
    let mut peers: Vec<Arc<UdpPeerTx>> = Vec::new();
    // Optional reorder queue used ONLY when `fault.reorder_depth > 1` in tests.
    let mut reorder_queue: Vec<(SocketAddr, [u8; MAX_UDP_PACKET], usize)> = Vec::new();
    let mut last_reorder_push: Option<Instant> = None;

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let cur_gen = tx_peers_gen.load(Ordering::Acquire);
        if cur_gen != cached_gen {
            let guard = tx_peers.lock().unwrap_or_else(|e| e.into_inner());
            peers.clear();
            peers.extend(guard.iter().cloned());
            cached_gen = cur_gen;
        }

        let now = Instant::now();
        let mut next_wait = keepalive_interval;
        let mut deadline = Deadline::Keepalive;
        let mut pacing = false;
        let mut more_audio_pending = false;

        for peer in &peers {
            if peer.removed.load(Ordering::Acquire) {
                continue;
            }

            // 1. Drain control packets (BenchPing / BenchPong) immediately.
            let controls = {
                let mut q = peer
                    .pending_control
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if q.is_empty() {
                    Vec::new()
                } else {
                    std::mem::take(&mut *q)
                }
            };
            for pkt in controls {
                peer.send_immediate(&socket, &pkt, fault.block_udp);
            }

            // Multipath: offer our addresses, probe the peer's, send waiting key datagrams.
            live_paths.clear();
            // Not before there is an address to send to: a hello or offer that could not leave
            // would still use up its turn.
            let reachable = !fault.block_udp
                && peer.target_addr.read().unwrap_or_else(|e| e.into_inner()).is_some();
            if announce.is_some() && !reachable {
                peer.live_paths.store(0, Ordering::Relaxed);
            }
            if let Some(announce) = announce.as_ref().filter(|_| reachable) {
                probes.clear();
                let (hello_due, offer_due) = {
                    let mut paths = peer.paths.lock().unwrap_or_else(|e| e.into_inner());
                    paths.probes_due(now, &mut probes);
                    paths.live(now, &mut live_paths);
                    (paths.hello_due(now), paths.offer_due(now))
                };
                peer.live_paths.store(live_paths.len(), Ordering::Relaxed);
                if hello_due {
                    // A kind every version knows: an older peer answers with a pong.
                    peer.send_immediate(
                        &socket,
                        &UdpPacket::BenchPing { seq: multipath::PATH_HELLO, sent_us: 0 },
                        fault.block_udp,
                    );
                }
                if offer_due {
                    let mut payload = Vec::with_capacity(1 + multipath::MAX_PATHS * 19);
                    multipath::encode_offer(
                        &announce.read().unwrap_or_else(|e| e.into_inner()),
                        &mut payload,
                    );
                    peer.send_payload(&socket, KIND_PATH_OFFER, &payload, &[], fault.block_udp);
                }
                for &(addr, token) in &probes {
                    peer.send_path_packet(&socket, PATH_PROBE, token, addr, fault.block_udp);
                }
                let reliable = {
                    let mut q = peer.pending_reliable.lock().unwrap_or_else(|e| e.into_inner());
                    if q.is_empty() { Vec::new() } else { std::mem::take(&mut *q) }
                };
                for payload in reliable {
                    peer.send_payload(&socket, KIND_RELIABLE, &payload, &live_paths, fault.block_udp);
                }
            }

            // 2. Drain single coalesced Motion slot with adaptive rate pacing (0 ms after idle,
            //    2–3 ms during high-rate 500–1000 Hz bursts so Wi-Fi airtime stays clear).
            let oldest = peer
                .pending_motion
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|(at, _)| *at);
            if let Some(oldest) = oldest {
                let pace = peer.adaptive_motion_pace();
                let wait = peer
                    .last_motion_tx
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .map(|prev| (prev + pace).min(oldest + MAX_MOTION_HOLD))
                    .map_or(Duration::ZERO, |at| at.saturating_duration_since(now));
                if !wait.is_zero() {
                    pacing = true;
                    if wait <= next_wait {
                        next_wait = wait;
                        deadline = Deadline::Pace;
                    }
                } else {
                    let motion = peer
                        .pending_motion
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take();
                    if let Some((enqueued_at, m)) = motion {
                        let wait_us = now.saturating_duration_since(enqueued_at).as_micros() as u64;
                        peer.metrics.record_udp_queue_wait_us(wait_us);
                        *peer.last_motion_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
                        if !fault.block_udp {
                            let target = *peer.target_addr.read().unwrap_or_else(|e| e.into_inner());
                            if let (Some(addr), Some(seq)) = (target, peer.next_seq()) {
                                let mut buf = [0u8; MAX_UDP_PACKET];
                                #[cfg(feature = "input-bench")]
                                input_trace::mark(Stage::Encode, m.seq);
                                let len = encrypt_udp_packet(
                                    &peer.tx_cipher,
                                    peer.tx_session_id,
                                    seq,
                                    &UdpPacket::Motion(m),
                                    &mut buf,
                                );
                                #[cfg(feature = "input-bench")]
                                input_trace::mark(Stage::Send, m.seq);
                                if rng.should_drop(fault.drop_percent) {
                                    // Consume a sequence number as a real on-path drop would.
                                    peer.record_tx(len, now);
                                } else if fault.reorder_depth > 1 {
                                    reorder_queue.push((addr, buf, len));
                                    last_reorder_push = Some(now);
                                    peer.record_tx(len, now);
                                    if reorder_queue.len() >= fault.reorder_depth {
                                        while let Some((dst, pkt_buf, pkt_len)) =
                                            reorder_queue.pop()
                                        {
                                            let _ = socket.send_to(&pkt_buf[..pkt_len], dst);
                                        }
                                        last_reorder_push = None;
                                    }
                                } else if peer.metrics.gauges.sent(
                                    Outbound::Motion, socket.send_to(&buf[..len], addr),
                                ) {
                                    peer.record_tx(len, now);
                                } else {
                                    peer.metrics.record_tx_drop();
                                }
                                // Multipath: the same datagram to every further live path.
                                // The receiver's replay window keeps whichever comes first.
                                for extra in &live_paths {
                                    if peer.metrics.gauges.sent(Outbound::Motion, socket.send_to(&buf[..len], *extra)) {
                                        peer.record_path_tx(len);
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // 3. Send tiny UDP keepalive ONLY when idle for `keepalive_interval` (100 ms).
            //    While motion or bench traffic is flowing, `last_udp_tx` is refreshed and zero
            //    redundant keepalives are emitted.
            let wait = {
                let mut last = peer.last_udp_tx.lock().unwrap_or_else(|e| e.into_inner());
                keepalive_wait(&mut last, now, keepalive_interval)
            };
            if wait.is_zero() {
                let t_us = peer.conn_start.elapsed().as_micros() as u64;
                peer.send_immediate(&socket, &UdpPacket::Keepalive { t_us }, fault.block_udp);
            } else if wait < next_wait {
                next_wait = wait;
                deadline = Deadline::Keepalive;
            }

        }

        // Service every peer's input first. A full AF41 socket drops audio without blocking TX.
        if let Some(socket) = &audio_socket {
            for peer in &peers {
                for _ in 0..MAX_AUDIO_BURST_PER_TICK {
                    let mut queue = peer.pending_audio.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(frame) = queue.pop_front() else {
                        break;
                    };
                    more_audio_pending |= !queue.is_empty();
                    drop(queue);
                    let wait_us = Instant::now()
                        .saturating_duration_since(frame.enqueued_at)
                        .as_micros() as u64;
                    peer.metrics.record_udp_queue_wait_us(wait_us);
                    peer.send_audio_immediate(
                        socket,
                        &frame.payload,
                        fault.block_udp,
                        frame.deadline,
                    );
                }
            }
        }

        // Flush any partial reorder buffer after a brief idle (10 ms) so tail packets still arrive.
        if !reorder_queue.is_empty() {
            if let Some(pushed_at) = last_reorder_push {
                if now.saturating_duration_since(pushed_at) >= Duration::from_millis(10) {
                    while let Some((dst, pkt_buf, pkt_len)) = reorder_queue.pop() {
                        let _ = socket.send_to(&pkt_buf[..pkt_len], dst);
                    }
                    last_reorder_push = None;
                } else if next_wait > Duration::from_millis(5) {
                    next_wait = Duration::from_millis(5);
                    deadline = Deadline::Other;
                }
            }
        }

        if more_audio_pending {
            continue;
        }

        let (lock, cv) = &*wake;
        let mut dirty = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *dirty {
            *dirty = false;
            continue;
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        if peers.is_empty() {
            drop(cv.wait_while(dirty, |dirty| !*dirty && !shutdown.load(Ordering::Acquire))
                .unwrap_or_else(|e| e.into_inner()));
            continue;
        }
        // Windows condition-variable timeouts can round a 2 ms motion deadline up to
        // 15.6 ms. Rust's thread sleep uses a high-resolution waitable timer. Sleep in short
        // slices so other peers can still send while this motion sample is coalescing.
        #[cfg(windows)]
        if next_wait <= MOTION_PACE_HIGH_RATE {
            drop(dirty);
            let requested = next_wait.min(Duration::from_millis(1));
            let before = Instant::now();
            std::thread::sleep(requested);
            record_wake_late(tx_wakes.peak(deadline), before, requested);
            #[cfg(all(test, feature = "input-bench"))]
            input_trace::TIMER_WAKES[1].fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "input-bench")]
            input_trace::pacer_sleep(requested, before.elapsed());
            continue;
        }
        let requested = next_wait.max(Duration::from_millis(1));
        let before = Instant::now();
        // XNU's tier 3 allows up to 4x the wait in extra slack. In the
        // opt-in experiment recheck the same deadline in short, signalable
        // waits. Never send early or slice the idle keepalive timer.
        #[cfg(target_os = "macos")]
        let slice = Duration::from_micros(tx_wakes.slice.load(Ordering::Relaxed));
        #[cfg(not(target_os = "macos"))]
        let slice = Duration::ZERO;
        let mut remaining = requested;
        let (mut guard, result) = loop {
            // A shorter keepalive timeout can still delay pending motion on
            // another link. Slice it too, but attribute it to its own deadline.
            let interval = pace_interval(pacing, remaining, slice);
            let (guard, result) = cv.wait_timeout(dirty, interval).unwrap_or_else(|e| e.into_inner());
            if !result.timed_out() || interval == remaining {
                break (guard, result);
            }
            remaining = requested.saturating_sub(before.elapsed());
            if remaining.is_zero() || *guard || shutdown.load(Ordering::Acquire) {
                break (guard, result);
            }
            dirty = guard;
        };
        // A signalled wake-up has no deadline to be late for; queue waits cover that case.
        if result.timed_out() {
            record_wake_late(tx_wakes.peak(deadline), before, requested);
            #[cfg(all(test, feature = "input-bench"))]
            input_trace::TIMER_WAKES[1].fetch_add(1, Ordering::Relaxed);
        }
        *guard = false;
    }
}

fn pace_interval(pacing: bool, remaining: Duration, slice: Duration) -> Duration {
    if pacing && !slice.is_zero() {
        remaining.min(slice)
    } else {
        remaining
    }
}

/// Record how much later than `requested` a timed sleep that began at `before` returned.
#[inline]
fn record_wake_late(peak_us: &AtomicU64, before: Instant, requested: Duration) {
    let late = before.elapsed().saturating_sub(requested);
    peak_us.fetch_max(late.as_micros() as u64, Ordering::Relaxed);
}

fn note_payload_send(g: &crate::gauges::Gauges, kind: u8, result: io::Result<usize>) -> bool {
    // Reliable copies can reveal the number of key events, including via errors.
    if kind == KIND_RELIABLE { result.is_ok() } else { g.sent(Outbound::Auxiliary, result) }
}

fn note_input_accept(g: &crate::gauges::Gauges, packet: &InputDatagram, at: Instant) {
    if !matches!(packet, InputDatagram::Reliable(_)) {
        g.accepted(at);
    }
}

fn is_transient_udp_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::Interrupted
            | io::ErrorKind::ConnectionReset
    ) || matches!(err.raw_os_error(), Some(10054 | 10040 | 10035))
}

/// Whether a datagram whose source is a dialable address is tried against the session key.
///
/// From the address the peer's connection came from: always, as before multipath. From any
/// other address only when all of this holds: the switch is on here, the peer has announced
/// that it runs multipath too, and the lane is one that multipath sends over further paths
/// (input and path probes; audio never leaves the first path). Everything else keeps the
/// address check of a node without the switch (SEAM-09-01).
fn source_may_reach_cipher(
    lane_byte: u8,
    from_peer_ip: bool,
    multipath: bool,
    peer_capable: impl FnOnce() -> bool,
) -> bool {
    from_peer_ip
        || (multipath && matches!(lane_byte, WIRE_LANE_INPUT | WIRE_LANE_PATH) && peer_capable())
}

#[allow(clippy::too_many_arguments)]
fn udp_rx_loop(
    socket: UdpSocket,
    rx_table: Arc<RwLock<HashMap<u32, Arc<UdpPeerRx>>>>,
    shutdown: Arc<AtomicBool>,
    block_udp: bool,
    on_motion: TimedMotion,
    datagram_handler: Arc<RwLock<Option<DatagramHandler>>>,
    rx_busy_max_us: Arc<AtomicU64>,
    unassigned: Arc<AtomicU64>,
    multipath: bool,
    on_reliable: Option<TimedReliable>,
    keepalive_handler: Arc<RwLock<Option<UdpKeepaliveCallback>>>,
) {
    let local_addr = socket.local_addr().ok();
    let mut buf = [0u8; 2048];
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        let (len, src_addr) = match socket.recv_from(&mut buf) {
            Ok(pair) => pair,
            Err(err) if is_transient_udp_error(&err) => {
                #[cfg(all(test, feature = "input-bench"))]
                if matches!(err.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) {
                    input_trace::TIMER_WAKES[0].fetch_add(1, Ordering::Relaxed);
                }
                continue;
            }
            Err(err) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                tracing::debug!(error = %err, "UDP recv_from error");
                continue;
            }
        };

        if shutdown.load(Ordering::Acquire) {
            break;
        }
        let received_at = Instant::now();
        if !(UDP_HEADER_LEN + 1 + UDP_TAG_LEN..=MAX_UDP_PACKET).contains(&len) {
            unassigned.fetch_add(1, Ordering::Relaxed);
            continue;
        }

        let Some((session_id, lane_byte, _hdr_seq)) = decode_header(&buf[..len]) else {
            unassigned.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        let peer_rx = {
            let tbl = rx_table.read().unwrap_or_else(|e| e.into_inner());
            tbl.get(&session_id).cloned()
        };
        let Some(peer_rx) = peer_rx else {
            unassigned.fetch_add(1, Ordering::Relaxed);
            continue;
        };
        // Multipath: the peer's datagrams may also come from its other addresses. They are
        // authenticated by the session key like any other. The address check is kept wherever
        // a further path cannot be the reason for another address (SEAM-09-01).
        let from_peer_ip =
            IpBackoffTracker::normalize_ip(src_addr.ip()) == peer_rx.expected_peer_ip;
        if !crate::discovery::is_dialable_peer_addr(src_addr)
            || !source_may_reach_cipher(lane_byte, from_peer_ip, multipath, || {
                peer_rx.tx_peer.paths.lock().unwrap_or_else(|e| e.into_inner()).is_peer_capable()
            })
        {
            if lane_byte == WIRE_LANE_INPUT {
                peer_rx.metrics.gauges.rejected(Reject::Source);
            }
            continue;
        }

        if lane_byte == WIRE_LANE_INPUT {
            let decrypted = {
                let mut replay = peer_rx.replay.lock().unwrap_or_else(|e| e.into_inner());
                let res =
                    open_input(&peer_rx.rx_cipher, &mut replay, &buf[..len], multipath);
                if res.is_ok() {
                    peer_rx
                        .input_lost_total
                        .store(replay.lost_packets(), Ordering::Relaxed);
                }
                res
            };
            let (seq, datagram) = match decrypted {
                Ok(packet) => packet,
                Err(reason) => {
                    // A duplicate is rejected before authentication, so its kind is
                    // unknown. Counting these on multipath can count key copies.
                    if !multipath || !matches!(reason, Reject::Replay) {
                        peer_rx.metrics.gauges.rejected(reason);
                    }
                    continue;
                }
            };
            note_input_accept(&peer_rx.metrics.gauges, &datagram, received_at);
            // Multipath: a datagram that came over a further path delivers what it carries and
            // nothing else. Whether the link is alive, and where to send, stay tied to the
            // first path, as without multipath.
            let further_path = multipath
                && (!from_peer_ip
                    || peer_rx
                        .tx_peer
                        .paths
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_candidate(src_addr));

            let now = Instant::now();
            peer_rx.rx_packets.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "input-bench")]
            if let InputDatagram::Packet(UdpPacket::Motion(m)) = &datagram {
                input_trace::received(m.seq, received_at, now);
            }
            peer_rx.rx_bytes.fetch_add(len as u64, Ordering::Relaxed);
            {
                let mut lt = peer_rx
                    .loss_tracker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                lt.record(seq, now);
            }

            // Only the input socket establishes input reachability. Report recovery after
            // learning its authenticated return port below.
            let elapsed = peer_rx.conn_start.elapsed();
            peer_rx.tx_peer.last_input_rx_ms.store(elapsed.as_millis() as u64, Ordering::Release);

            // Only allow updating the UDP return port from authenticated Input-lane packets
            // whose normalized source IP matches the authenticated TCP peer IP (audio TX uses
            // a separate ephemeral port and must never overwrite `target_addr`).
            if !further_path {
                let mut target = peer_rx
                    .tx_peer
                    .target_addr
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if *target != Some(src_addr) {
                    *target = Some(src_addr);
                    if let Some(port) = peer_rx.tx_peer.announced_port {
                        peer_rx.metrics.gauges.port_changed(port != src_addr.port());
                    }
                }
            }

            if !further_path {
                peer_rx.tx_peer.record_inbound(&peer_rx.last_rx_ms, elapsed);
            }
            // Avoid an atomic write on healthy packets.
            let recovery_requested = peer_rx.tx_peer.report_udp_recovery.load(Ordering::Acquire)
                && peer_rx.tx_peer.report_udp_recovery.swap(false, Ordering::AcqRel);
            if recovery_requested {
                peer_rx.tx_peer.local_udp_rx_notify.notify_one();
                peer_rx.tx_peer.send_immediate(
                    &socket,
                    &UdpPacket::Keepalive { t_us: peer_rx.conn_start.elapsed().as_micros() as u64 },
                    block_udp,
                );
            }

            // Multipath: any of its own datagram kinds says the peer takes part.
            if multipath
                && !matches!(
                    datagram,
                    InputDatagram::Packet(
                        UdpPacket::Motion(_)
                            | UdpPacket::Keepalive { .. }
                            | UdpPacket::BenchPing { .. }
                            | UdpPacket::BenchPong { .. }
                    )
                )
            {
                peer_rx.tx_peer.paths.lock().unwrap_or_else(|e| e.into_inner()).peer_is_capable();
            }
            let packet = match datagram {
                InputDatagram::Packet(packet) => packet,
                InputDatagram::PathOffer(addrs) => {
                    // Addresses in the form this socket sends to, nothing undialable and
                    // nothing outside the local network (SEAM-09-03).
                    let addrs: Vec<SocketAddr> = addrs
                        .into_iter()
                        .filter(|a| multipath::offered_addr_allowed(*a, peer_rx.expected_peer_ip))
                        .filter_map(|a| match local_addr {
                            Some(local) => normalize_udp_target(local, a.ip(), a.port()),
                            None => Some(a),
                        })
                        .filter(|a| crate::discovery::is_dialable_peer_addr(*a))
                        .collect();
                    let primary =
                        *peer_rx.tx_peer.target_addr.read().unwrap_or_else(|e| e.into_inner());
                    peer_rx
                        .tx_peer
                        .paths
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .set_candidates(&addrs, primary, now);
                    continue;
                }
                InputDatagram::Reliable(payload) => {
                    if let Some(on_reliable) = &on_reliable {
                        let alive_guard = peer_rx.alive.lock().unwrap_or_else(|e| e.into_inner());
                        if *alive_guard {
                            peer_rx
                                .reliable_rx
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .take_datagram(&payload, |msg| {
                                    let receipt = peer_rx.metrics.gauges.for_message(received_at, &msg);
                                    on_reliable(peer_rx.peer_id, msg, receipt)
                                });
                        }
                    }
                    continue;
                }
            };
            match packet {
                UdpPacket::Motion(motion) => {
                    let gap_us = {
                        let mut jitter = peer_rx.jitter.lock().unwrap_or_else(|e| e.into_inner());
                        jitter.record_and_gap(now, peer_rx.peer_id)
                    };
                    if let Some(gap_us) = gap_us {
                        peer_rx.metrics.record_motion_gap_us(gap_us);
                    }
                    let alive_guard = peer_rx.alive.lock().unwrap_or_else(|e| e.into_inner());
                    if *alive_guard {
                        if motion.seq != 0 && motion.epoch != 0 {
                            peer_rx.metrics.gauges.motion(false, received_at);
                        }
                        let receipt = (motion.seq != 0 && motion.epoch != 0)
                            .then(|| peer_rx.metrics.gauges.receive(received_at));
                        on_motion(peer_rx.peer_id, motion, receipt);
                    }
                }
                UdpPacket::Keepalive { t_us } => {
                    // Already updated `udp_rx_seen`, `last_rx_ms`, and loss tracker.
                    // Both ends count from their own connection start, so the difference is the
                    // one-way delay plus a constant: its changes show delay in this direction.
                    let offset_us = (elapsed.as_micros() as i64).saturating_sub(t_us as i64);
                    peer_rx.metrics.record_keepalive_offset_us(offset_us);
                    peer_rx.metrics.record_delay_sample(now, offset_us, true);
                    let on_keepalive = keepalive_handler.read().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(on_keepalive) = on_keepalive {
                        if *peer_rx.alive.lock().unwrap_or_else(|e| e.into_inner()) {
                            on_keepalive(peer_rx.peer_id, offset_us);
                        }
                    }
                }
                UdpPacket::BenchPing { seq: multipath::PATH_HELLO, .. } if multipath => {
                    // The peer's hello. No pong: it is not measuring anything.
                    peer_rx
                        .tx_peer
                        .paths
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .peer_is_capable();
                }
                // An older peer's answer to our hello.
                UdpPacket::BenchPong { seq: multipath::PATH_HELLO, .. } if multipath => {}
                UdpPacket::BenchPing { seq, sent_us } => {
                    let allowed = peer_rx
                        .bench_ping_rl
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .allow(now);
                    if allowed {
                        peer_rx.tx_peer.send_immediate(
                            &socket,
                            &UdpPacket::BenchPong { seq, sent_us },
                            block_udp,
                        );
                    }
                }
                UdpPacket::BenchPong { seq, sent_us } => {
                    let sink = peer_rx
                        .bench_tx
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(tx) = sink {
                        let _ = tx.try_send(BenchPongSample {
                            seq,
                            sent_us,
                            rx_at: now,
                        });
                    }
                }
            }
            rx_busy_max_us.fetch_max(received_at.elapsed().as_micros() as u64, Ordering::Relaxed);
        } else if lane_byte == WIRE_LANE_PATH {
            // Multipath: a probe is answered to wherever it came from; an answer marks the
            // address its probe went to as a live path. Neither counts as link traffic.
            if !multipath {
                continue;
            }
            let opened = {
                let mut replay = peer_rx.path_replay.lock().unwrap_or_else(|e| e.into_inner());
                decrypt_path_packet(&peer_rx.rx_cipher, &mut replay, &buf[..len])
            };
            let Some((kind, token)) = opened else {
                continue;
            };
            if kind == PATH_PROBE {
                peer_rx.tx_peer.send_path_packet(&socket, PATH_ECHO, token, src_addr, block_udp);
            }
            let mut paths = peer_rx.tx_peer.paths.lock().unwrap_or_else(|e| e.into_inner());
            paths.peer_is_capable();
            if kind == PATH_ECHO {
                paths.echoed(token, Instant::now());
            }
        } else if let Some(lane) = DatagramLane::from_u8(lane_byte) {
            let decrypted = {
                let mut replay = peer_rx
                    .audio_replay
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let res = decrypt_lane_datagram(&peer_rx.rx_cipher, lane, &mut replay, &buf[..len]);
                if res.is_some() {
                    peer_rx
                        .audio_lost_total
                        .store(replay.lost_packets(), Ordering::Relaxed);
                }
                res
            };
            let Some((_seq, payload)) = decrypted else {
                continue;
            };

            peer_rx.rx_packets.fetch_add(1, Ordering::Relaxed);
            peer_rx.rx_bytes.fetch_add(len as u64, Ordering::Relaxed);
            peer_rx.audio_rx_bytes.fetch_add(len as u64, Ordering::Relaxed);
            peer_rx.tx_peer.record_inbound(&peer_rx.last_rx_ms, peer_rx.conn_start.elapsed());

            let alive = peer_rx.alive.lock().unwrap_or_else(|e| e.into_inner());
            if *alive {
                let cb = datagram_handler
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(handler) = cb {
                    handler(peer_rx.peer_id, lane, payload);
                }
            }
            drop(alive);
            rx_busy_max_us.fetch_max(received_at.elapsed().as_micros() as u64, Ordering::Relaxed);
        } else {
            peer_rx.metrics.gauges.rejected(Reject::Format);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        pub(super) static AFTER_TRANSPORT_READ: std::cell::Cell<Option<fn(&UdpPeerTx)>> =
            const { std::cell::Cell::new(None) };
    }

    #[test]
    fn gauge_transport_late_udp_observation_cannot_undo_fallback() {
        let metrics = Arc::new(PeerLinkMetrics::new());
        let (tx, _) = unconnected_pair(HostId::from_u128(1), 1, metrics.clone());
        tx.udp_fallback.store(true, Ordering::Release); // First half of set_fallback_active.
        tx.set_peer_udp_rx_seen(true);
        metrics.gauges.take(Instant::now());

        // The reader has confirmed UDP between the heartbeat's fallback store
        // and its observation. Suspend that observation after the read until
        // the reader has recorded TCP in a distinct microsecond.
        AFTER_TRANSPORT_READ.set(Some(|tx| {
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(1));
                    tx.set_peer_udp_rx_seen(false);
                });
            });
        }));
        tx.observe_transport();
        tx.set_peer_udp_rx_seen(false); // Repeated negative reports do not refresh the copy.
        assert!(tx.is_fallback_active());
        let (state, row) = metrics.gauges.take_with_transport(Instant::now());
        assert_eq!((state, row.transport_switch_n), (2, 1));
    }

    #[test]
    fn gauge_transport_keeps_sequential_changes_in_one_microsecond() {
        let metrics = PeerLinkMetrics::new();
        let at = Instant::now();
        metrics.gauges.transport(1, at);
        metrics.gauges.transport(2, at);
        let (state, row) = metrics.gauges.take_with_transport(at);
        assert_eq!((state, row.transport_switch_n), (2, 2));
    }

    /// SEAM-09-01. Which datagrams are tried against the session key, by source address.
    #[test]
    fn another_source_address_reaches_the_cipher_only_where_multipath_needs_it() {
        let audio = DatagramLane::Audio as u8;
        let never = || -> bool { panic!("the path set is not consulted") };
        // From the peer's own address: always, and without looking at the path set.
        for lane in [WIRE_LANE_INPUT, audio, WIRE_LANE_PATH] {
            for multipath in [false, true] {
                assert!(source_may_reach_cipher(lane, true, multipath, never));
            }
        }
        // Switch off: no other address, on any lane, whatever the peer is.
        for lane in [WIRE_LANE_INPUT, audio, WIRE_LANE_PATH] {
            assert!(!source_may_reach_cipher(lane, false, false, never));
        }
        // Switch on, but the peer never announced multipath: as with the switch off.
        for lane in [WIRE_LANE_INPUT, WIRE_LANE_PATH] {
            assert!(!source_may_reach_cipher(lane, false, true, || false));
        }
        // Audio is never sent over a further path, so it keeps the address check.
        assert!(!source_may_reach_cipher(audio, false, true, || true));
        assert!(!source_may_reach_cipher(7, false, true, || true));
        // Both ends run multipath: input and probes may come from the peer's other addresses.
        assert!(source_may_reach_cipher(WIRE_LANE_INPUT, false, true, || true));
        assert!(source_may_reach_cipher(WIRE_LANE_PATH, false, true, || true));
    }

    /// A measurement for the security review (SEAM-09-02), not a check: what one datagram that
    /// fails the key check costs the receiving thread. Run with
    /// `cargo test --release -p seam-net --lib -- --ignored cost_of_a_forged --nocapture`.
    #[test]
    #[ignore]
    fn cost_of_a_forged_datagram() {
        let cipher = ChaCha20Poly1305::new_from_slice(&[7u8; 32]).unwrap();
        let replay = Mutex::new(ReplayWindow::new());
        for (label, body) in [("motion-sized", 17usize), ("largest input-lane", MAX_MULTIPATH_PLAINTEXT)] {
            let mut datagram = vec![0x5au8; UDP_HEADER_LEN + body + UDP_TAG_LEN];
            encode_header(1, WIRE_LANE_INPUT, 5, &mut datagram);
            let rounds = 200_000u32;
            let start = Instant::now();
            for _ in 0..rounds {
                let mut replay = replay.lock().unwrap();
                assert!(decrypt_input_datagram(&cipher, &mut replay, &datagram, true).is_none());
            }
            println!("{label}: {:.0} ns per forged datagram", start.elapsed().as_nanos() as f64 / f64::from(rounds));
        }
    }

    #[test]
    fn gauge_rejects_do_not_change_authentication_or_replay() {
        let cipher = ChaCha20Poly1305::new_from_slice(&[7u8; 32]).unwrap();
        let mut replay = ReplayWindow::new();
        let mut bytes = [0; MAX_UDP_PACKET];
        let n = encrypt_udp_packet(&cipher, 1, 1, &UdpPacket::Keepalive { t_us: 8 }, &mut bytes);
        let g = crate::gauges::Gauges::default();
        let mut check = |data: &[u8]| {
            open_input(&cipher, &mut replay, data, false).map_err(|cause| g.rejected(cause)).is_ok()
        };
        assert!(!check(&bytes[..1]));
        bytes[n - 1] ^= 1;
        assert!(!check(&bytes[..n]));
        bytes[n - 1] ^= 1;
        assert!(check(&bytes[..n]));
        assert!(!check(&bytes[..n]));
        let s = g.take(Instant::now());
        assert_eq!((s.udp_format_n, s.udp_auth_n, s.udp_replay_n), (1, 1, 1));
    }

    #[test]
    fn keepalive_deadline_follows_last_datagram() {
        let start = Instant::now();
        let interval = Duration::from_millis(100);
        let mut last = start + Duration::from_millis(90);
        assert_eq!(keepalive_wait(&mut last, start + interval, interval), Duration::from_millis(90));
        let idle_deadline = last + interval;
        assert_eq!(keepalive_wait(&mut last, idle_deadline, interval), Duration::ZERO);
        assert_eq!(keepalive_wait(&mut last, idle_deadline, interval), interval);
    }

    #[test]
    fn gauge_loopback_reliable_key_and_its_extra_copy_leave_udp_observations_unchanged() {
        let addr = SocketAddr::new(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
        let primary = UdpSocket::bind(addr).unwrap();
        let extra = UdpSocket::bind(addr).unwrap();
        extra.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        // Block background transmissions by the receiving channel, including its
        // own keepalives. The sender below uses the real payload and socket paths.
        let channel = UdpChannel::start_timed(
            addr, Some(addr), DEFAULT_UDP_KEEPALIVE_INTERVAL,
            UdpFaultConfig {
                block_udp: true,
                multipath: MultipathConfig { enabled: Some(true), announce: Some(addr) },
                ..Default::default()
            },
            Arc::new(|_, _, _| {}),
            Some(Arc::new(move |_, msg, receipt| tx.send((msg, receipt.is_some())).unwrap())),
            None,
        ).unwrap();
        let id = HostId::from_u128(1);
        let keys = |outgoing| UdpSessionKeys::derive(&[1; 32], &[2; 32], &[3; 32], outgoing);
        let (receiver, _) = channel.register_peer(
            id, 1, keys(false), addr.ip(), Some(primary.local_addr().unwrap()), Instant::now(),
            Arc::default(), Arc::new(Mutex::new(true)), Arc::new(PeerLinkMetrics::new()),
        ).unwrap();
        let (sender, _) = peer_pair(
            id, 1, keys(true), addr.ip(), Some(channel.local_addr()), Instant::now(),
            Arc::default(), Arc::new(Mutex::new(true)), Arc::new(PeerLinkMetrics::new()),
            (false, true, Arc::default()),
        );
        let now = Instant::now();
        let before_rx = receiver.metrics.gauges.take(now);
        let before_tx = sender.metrics.gauges.take(now);
        let key = seam_proto::Message::Key {
            epoch: 1, motion_seq: 5, cum_dx: 1.0, cum_dy: 0.0, usage: 4, down: true, hops: 1,
        };
        let mut lane = multipath::ReliableTx::default();
        let payload = lane.queued(&key, lane.classify(&key), Some(seam_proto::encode_message(&key).unwrap())).unwrap();
        sender.send_payload(&primary, KIND_RELIABLE, &payload, &[extra.local_addr().unwrap()], false);
        let (delivered, timed) = rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(delivered, seam_proto::Message::Key { down: true, .. }) && !timed);
        let mut buf = [0; MAX_UDP_PACKET];
        let (n, _) = extra.recv_from(&mut buf).unwrap();
        extra.send_to(&buf[..n], channel.local_addr()).unwrap();
        // A marker on the same loopback socket follows the duplicate in the receive queue.
        extra.send_to(&[0], channel.local_addr()).unwrap();
        let end = Instant::now() + Duration::from_secs(3);
        while channel.take_unassigned() == 0 {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(1));
        }
        channel.shutdown();
        assert!(rx.try_recv().is_err());
        assert_eq!(sender.metrics.gauges.take(now), before_tx);
        assert_eq!(receiver.metrics.gauges.take(now), before_rx);
    }

    #[test]
    fn gauge_multipath_reliable_deliveries_do_not_count_as_input_evidence() {
        let g = crate::gauges::Gauges::default();
        let now = Instant::now();
        let baseline = g.take(now);
        assert!(note_payload_send(&g, KIND_RELIABLE, Ok(80)));
        assert!(!note_payload_send(&g, KIND_RELIABLE, Err(io::ErrorKind::WouldBlock.into())));
        note_input_accept(&g, &InputDatagram::Reliable(vec![1]), now);
        assert_eq!(g.take(now), baseline);

        assert!(note_payload_send(&g, KIND_PATH_OFFER, Ok(80)));
        note_input_accept(&g, &InputDatagram::PathOffer(vec![]), now);
        let row = g.take(now);
        assert_eq!((row.udp_aux_tx_n, row.udp_accept_n, row.last_udp_input_us), (1, 1, 0));
    }

    #[test]
    fn demux_collision_preserves_registered_session() {
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let channel = UdpChannel::start(
            addr,
            Some(addr),
            DEFAULT_UDP_KEEPALIVE_INTERVAL,
            UdpFaultConfig::default(),
            Arc::new(|_, _| {}),
            None,
            None,
        )
        .unwrap();
        let keys = UdpSessionKeys::derive(&[1; 32], &[2; 32], &[3; 32], true);
        let register = |conn_id| {
            channel.register_peer(
                HostId::from_u128(1),
                conn_id,
                keys.clone(),
                addr.ip(),
                None,
                Instant::now(),
                Arc::new(AtomicU64::new(0)),
                Arc::new(Mutex::new(true)),
                Arc::new(PeerLinkMetrics::new()),
            )
        };
        let (first, _) = register(1).unwrap();
        assert!(!first.is_local_udp_rx_seen(Duration::from_secs(2)));
        first.last_input_rx_ms.store(0, Ordering::Release);
        assert!(first.is_local_udp_rx_seen(Duration::from_secs(2)));
        assert!(!first.is_local_udp_rx_seen(Duration::ZERO));
        for _ in 0..2 {
            first.set_peer_udp_rx_seen(true);
            assert!(first.is_udp_active());
            first.set_peer_udp_rx_seen(false);
            assert!(first.is_fallback_active());
        }
        assert_eq!(first.metrics.gauges.take(Instant::now()).transport_switch_n, 4);
        assert!(register(2).is_err());
        assert_eq!(channel.rx_table.read().unwrap()[&keys.rx_session_id].conn_id, 1);
        channel.unregister_peer(keys.rx_session_id, &first);
        let (_next, _) = register(3).unwrap();
        channel.unregister_peer(keys.rx_session_id, &first);
        assert_eq!(channel.rx_table.read().unwrap()[&keys.rx_session_id].conn_id, 3);
        channel.shutdown();
    }

    #[test]
    fn replay_window_1024_boundaries_duplicates_and_jumps() {
        let mut rw = ReplayWindow::new();

        // seq 0 is always rejected.
        assert!(!rw.check(0));
        assert!(!rw.accept(0));

        // Sequential accept 1..=1024.
        for s in 1..=1024 {
            assert!(rw.check(s), "expected check({s}) = true");
            assert!(rw.accept(s), "expected accept({s}) = true");
            assert!(!rw.check(s), "duplicate {s} must fail check");
            assert!(!rw.accept(s), "duplicate {s} must fail accept");
        }

        // Advance by 1 to 1025: seq=1 is now diff=1024 (outside window), seq=2 is diff=1023 (already seen).
        assert!(rw.accept(1025));
        assert!(!rw.check(1));
        assert!(!rw.check(2));

        // Out-of-order within window: jump to 2050, then 2050 - 1023 = 1027 (unseen!) is accepted,
        // while 1026 (diff = 1024) is outside window and rejected.
        assert!(rw.accept(2050));
        assert!(!rw.check(1026));
        assert!(rw.check(1027));
        assert!(rw.accept(1027));
        assert!(!rw.accept(1027)); // duplicate rejected
        assert!(rw.accept(1500));
        assert!(!rw.accept(1500));

        // Huge jump > 1024 clears entire old bitmap cleanly.
        assert!(rw.accept(10_000));
        assert!(!rw.check(8976));
        assert!(rw.accept(8977));
        assert!(!rw.accept(8977));
    }

    #[test]
    fn udp_packet_compact_and_full_encrypt_decrypt_and_tamper_rejected() {
        let hh = [0x11u8; 32];
        let n1 = [0x22u8; 32];
        let n2 = [0x33u8; 32];
        let init = UdpSessionKeys::derive(&hh, &n1, &n2, true);
        let resp = UdpSessionKeys::derive(&hh, &n1, &n2, false);
        assert_eq!(init.tx_session_id, resp.rx_session_id);
        assert_eq!(init.rx_session_id, resp.tx_session_id);
        assert_eq!(init.tx_key, resp.rx_key);
        assert_eq!(init.rx_key, resp.tx_key);
        assert_ne!(init.tx_key, init.rx_key);
        assert_ne!(init.tx_session_id, init.rx_session_id);

        let tx_cipher = ChaCha20Poly1305::new_from_slice(&init.tx_key).unwrap();
        let rx_cipher = ChaCha20Poly1305::new_from_slice(&resp.rx_key).unwrap();
        let mut replay = ReplayWindow::new();

        let packets = [
            // Compact motion (exact in f32, epoch/seq fit in u32) -> 44 bytes!
            UdpPacket::Motion(Motion {
                epoch: 7,
                seq: 42,
                cum_dx: 123.5,
                cum_dy: -88.25,
            }),
            // Full precision motion (requires f64) -> 60 bytes!
            UdpPacket::Motion(Motion {
                epoch: u64::from(u32::MAX) + 5,
                seq: 43,
                cum_dx: 0.123_456_789_012_345,
                cum_dy: -0.987_654_321_098_765,
            }),
            UdpPacket::Keepalive { t_us: 999_000 },
            UdpPacket::BenchPing {
                seq: 1,
                sent_us: 12_345,
            },
            UdpPacket::BenchPong {
                seq: 1,
                sent_us: 12_345,
            },
        ];

        for (idx, pkt) in packets.iter().enumerate() {
            let seq = (idx + 1) as u64;
            let mut buf = [0u8; MAX_UDP_PACKET];
            let len = encrypt_udp_packet(&tx_cipher, init.tx_session_id, seq, pkt, &mut buf);
            if idx == 0 {
                assert_eq!(len, 44, "compact motion datagram must be 44 bytes");
            } else if idx == 1 {
                assert_eq!(len, 60, "full motion datagram must be 60 bytes");
            }

            // Tampered header (session_id or lane or seq) MUST fail AEAD and NOT advance replay!
            let mut tampered = buf;
            tampered[0] ^= 0x01;
            assert!(decrypt_udp_packet(&rx_cipher, &mut replay, &tampered[..len]).is_none());

            let mut wrong_lane = buf;
            wrong_lane[4] = DatagramLane::Audio as u8;
            assert!(decrypt_udp_packet(&rx_cipher, &mut replay, &wrong_lane[..len]).is_none());

            let mut forged_seq = buf;
            forged_seq[5..11].copy_from_slice(&999_999u64.to_le_bytes()[..6]);
            assert!(decrypt_udp_packet(&rx_cipher, &mut replay, &forged_seq[..len]).is_none());

            // Authentic packet succeeds and replays are rejected.
            let (got_seq, got_pkt) =
                decrypt_udp_packet(&rx_cipher, &mut replay, &buf[..len]).expect("decrypt ok");
            assert_eq!(got_seq, seq);
            assert_eq!(&got_pkt, pkt);
            assert!(decrypt_udp_packet(&rx_cipher, &mut replay, &buf[..len]).is_none());
        }
    }

    #[test]
    fn audio_lane_has_disjoint_nonce_space_and_independent_replay_window() {
        let hh = [0x77u8; 32];
        let n1 = [0x88u8; 32];
        let n2 = [0x99u8; 32];
        let init = UdpSessionKeys::derive(&hh, &n1, &n2, true);
        let resp = UdpSessionKeys::derive(&hh, &n1, &n2, false);
        let tx_cipher = ChaCha20Poly1305::new_from_slice(&init.tx_key).unwrap();
        let rx_cipher = ChaCha20Poly1305::new_from_slice(&resp.rx_key).unwrap();

        let mut input_replay = ReplayWindow::new();
        let mut audio_replay = ReplayWindow::new();

        // Both lanes start at seq=1 under the same session key: nonces MUST differ!
        let mut input_buf = [0u8; MAX_UDP_PACKET];
        let input_len = encrypt_udp_packet(
            &tx_cipher,
            init.tx_session_id,
            1,
            &UdpPacket::Keepalive { t_us: 42 },
            &mut input_buf,
        );
        let payload = b"opus-frame-payload-0123456789";
        let mut audio_buf = [0u8; MAX_UDP_PACKET];
        let audio_len = encrypt_lane_datagram(
            &tx_cipher,
            init.tx_session_id,
            DatagramLane::Audio,
            1,
            payload,
            &mut audio_buf,
        )
        .unwrap();

        // Cross-lane decryption MUST fail even if header lane byte is forged.
        assert!(decrypt_udp_packet(&rx_cipher, &mut input_replay, &audio_buf[..audio_len]).is_none());
        let mut forged_to_input = audio_buf;
        forged_to_input[4] = WIRE_LANE_INPUT;
        assert!(
            decrypt_udp_packet(&rx_cipher, &mut input_replay, &forged_to_input[..audio_len])
                .is_none()
        );
        assert!(decrypt_lane_datagram(
            &rx_cipher,
            DatagramLane::Audio,
            &mut audio_replay,
            &input_buf[..input_len]
        )
        .is_none());

        // Valid decryption on each lane succeeds independently.
        let (iseq, _) = decrypt_udp_packet(&rx_cipher, &mut input_replay, &input_buf[..input_len])
            .expect("input decrypt");
        let (aseq, got_payload) = decrypt_lane_datagram(
            &rx_cipher,
            DatagramLane::Audio,
            &mut audio_replay,
            &audio_buf[..audio_len],
        )
        .expect("audio decrypt");
        assert_eq!(iseq, 1);
        assert_eq!(aseq, 1);
        assert_eq!(got_payload, payload);

        // Advancing audio seq by 5000 MUST NOT evict input seq=2 from input_replay!
        let mut audio_buf2 = [0u8; MAX_UDP_PACKET];
        let audio_len2 = encrypt_lane_datagram(
            &tx_cipher,
            init.tx_session_id,
            DatagramLane::Audio,
            5000,
            payload,
            &mut audio_buf2,
        )
        .unwrap();
        assert!(decrypt_lane_datagram(
            &rx_cipher,
            DatagramLane::Audio,
            &mut audio_replay,
            &audio_buf2[..audio_len2]
        )
        .is_some());

        let mut input_buf2 = [0u8; MAX_UDP_PACKET];
        let input_len2 = encrypt_udp_packet(
            &tx_cipher,
            init.tx_session_id,
            2,
            &UdpPacket::Keepalive { t_us: 99 },
            &mut input_buf2,
        );
        assert!(
            decrypt_udp_packet(&rx_cipher, &mut input_replay, &input_buf2[..input_len2]).is_some()
        );
    }

    #[test]
    fn fuzz_decrypt_udp_packet_never_panics_and_rejects_non_finite_motion() {
        let hh = [0x44u8; 32];
        let n1 = [0x55u8; 32];
        let n2 = [0x66u8; 32];
        let init = UdpSessionKeys::derive(&hh, &n1, &n2, true);
        let resp = UdpSessionKeys::derive(&hh, &n1, &n2, false);
        let tx_cipher = ChaCha20Poly1305::new_from_slice(&init.tx_key).unwrap();
        let rx_cipher = ChaCha20Poly1305::new_from_slice(&resp.rx_key).unwrap();
        let mut replay = ReplayWindow::new();

        // Non-finite motion deltas must be rejected at decryption boundary.
        for bad in [
            Motion {
                epoch: 1,
                seq: 1,
                cum_dx: f64::NAN,
                cum_dy: 0.0,
            },
            Motion {
                epoch: 1,
                seq: 2,
                cum_dx: f64::INFINITY,
                cum_dy: 1.0,
            },
            Motion {
                epoch: 1,
                seq: 3,
                cum_dx: 0.0,
                cum_dy: f64::NEG_INFINITY,
            },
        ] {
            let mut buf = [0u8; MAX_UDP_PACKET];
            let len = encrypt_udp_packet(
                &tx_cipher,
                init.tx_session_id,
                bad.seq,
                &UdpPacket::Motion(bad),
                &mut buf,
            );
            assert!(decrypt_udp_packet(&rx_cipher, &mut replay, &buf[..len]).is_none());
        }

        // Random bytes of arbitrary lengths must never panic.
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..2000 {
            let len = (next_u64() as usize) % 256;
            let mut buf = vec![0u8; len];
            for b in &mut buf {
                *b = (next_u64() & 0xFF) as u8;
            }
            assert!(decrypt_udp_packet(&rx_cipher, &mut replay, &buf).is_none());
        }

        // Verify next_seq refuses wrap near MAX_UDP_SEQ (no nonce reuse).
        let peer_tx = UdpPeerTx {
            peer_id: HostId::from_u128(1),
            conn_id: 1,
            announced_port: None,
            target_addr: RwLock::new(None),
            tx_session_id: init.tx_session_id,
            tx_cipher,
            tx_seq: AtomicU64::new(MAX_UDP_SEQ - 1),
            audio_tx_seq: AtomicU64::new(MAX_UDP_SEQ - 1),
            conn_start: Instant::now(),
            pending_motion: Mutex::new(None),
            pending_control: Mutex::new(Vec::new()),
            pending_audio: Mutex::new(VecDeque::new()),
            audio_available: true,
            last_motion_enqueue: Mutex::new(None),
            enqueue_interval_ewma_us: AtomicU64::new(8_000),
            last_motion_tx: Mutex::new(None),
            last_udp_tx: Mutex::new(Instant::now()),
            tx_packets: AtomicU64::new(0),
            tx_bytes: AtomicU64::new(0),
            input_tx_bytes: AtomicU64::new(0),
            audio_tx_bytes: AtomicU64::new(0),
            metrics: Arc::new(PeerLinkMetrics::new()),
            last_input_rx_ms: AtomicU64::new(u64::MAX),
            local_udp_rx_notify: Arc::new(Notify::new()),
            report_udp_recovery: AtomicBool::new(true),
            peer_udp_rx_seen: Arc::new(AtomicBool::new(false)),
            udp_fallback: Arc::new(AtomicBool::new(false)),
            removed: AtomicBool::new(false),
            wake: Arc::new((Mutex::new(false), Condvar::new())),
            multipath: false,
            paths: Mutex::new(PathSet::default()),
            live_paths: AtomicUsize::new(0),
            reliable_tx: Mutex::new(ReliableTx::default()),
            pending_reliable: Mutex::new(Vec::new()),
            path_tx_seq: AtomicU64::new(1),
            path_tx_packets: AtomicU64::new(0),
            path_tx_bytes: AtomicU64::new(0),
        };
        assert_eq!(peer_tx.next_seq(), Some(MAX_UDP_SEQ - 1));
        assert_eq!(peer_tx.next_seq(), None);
        assert_eq!(peer_tx.next_seq(), None);
        assert_eq!(peer_tx.next_audio_seq(), Some(MAX_UDP_SEQ - 1));
        assert_eq!(peer_tx.next_audio_seq(), None);
    }

    #[test]
    fn wake_late_separates_deadlines_and_keeps_policy() {
        let wakes = TxWakes::default();
        wakes.peak(Deadline::Pace).store(4000, Ordering::Relaxed);
        wakes.peak(Deadline::Keepalive).store(75000, Ordering::Relaxed);
        wakes.class.store(33, Ordering::Relaxed);
        wakes.result.store(-1, Ordering::Relaxed);
        let first = wakes.drain();
        assert_eq!(first.udp_qos_result, -1);
        assert_eq!((first.udp_pace_late_us, first.udp_keepalive_late_us, first.udp_tx_late_max_us), (4000, 75000, 75000));
        let next = wakes.drain();
        assert_eq!((next.udp_tx_late_max_us, next.udp_qos_class), (0, 33));
        let wait = Duration::from_millis(2);
        let slice = Duration::from_micros(200);
        assert_eq!(pace_interval(true, wait, Duration::ZERO), wait);
        assert_eq!(pace_interval(false, wait, slice), wait);
        assert_eq!(pace_interval(true, wait, slice), slice);
        assert_eq!(pace_interval(true, slice / 2, slice), slice / 2);
    }

    #[test]
    fn pace_slices_bound_simulated_tier_three_slack() {
        // XNU on macOS: tier 3 adds at most min(4 * wait, 75 ms).
        let wake = |pacing, requested: Duration, slice| {
            let mut elapsed = Duration::ZERO;
            while elapsed < requested {
                let wait = pace_interval(pacing, requested - elapsed, slice);
                elapsed += wait + (wait * 4).min(Duration::from_millis(75));
            }
            elapsed
        };
        let pace = Duration::from_millis(2);
        let idle = Duration::from_millis(100);
        let short = Duration::from_micros(200);
        assert_eq!(wake(true, pace, Duration::ZERO), pace * 5);
        assert_eq!(wake(true, pace, short), pace);
        let earlier_keepalive = Duration::from_millis(1);
        assert_eq!(wake(true, earlier_keepalive, short), earlier_keepalive);
        assert!(wake(false, earlier_keepalive, short) > pace);
        assert_eq!(wake(false, idle, short), idle + Duration::from_millis(75));
    }

    #[test]
    fn wake_late_records_only_the_overshoot() {
        let peak = AtomicU64::new(0);
        let before = Instant::now() - Duration::from_millis(30);
        // Asked for 10 ms, came back 30 ms later: at least 20 ms late.
        record_wake_late(&peak, before, Duration::from_millis(10));
        let late = peak.load(Ordering::Relaxed);
        assert!((20_000..1_000_000).contains(&late), "late_us={late}");
        // A wake-up before the deadline is not late and never lowers the peak.
        record_wake_late(&peak, Instant::now(), Duration::from_secs(60));
        assert_eq!(peak.load(Ordering::Relaxed), late);
    }

    #[test]
    fn replay_window_lost_packets_tracks_gaps_and_reorders() {
        let mut rw = ReplayWindow::new();
        assert_eq!(rw.lost_packets(), 0);

        // Starting mid-stream (e.g. seq 5) does not count pre-session packets as lost.
        assert!(rw.accept(5));
        assert_eq!(rw.lost_packets(), 0);

        assert!(rw.accept(6));
        assert_eq!(rw.lost_packets(), 0);

        // Skip seq 7 and 8 -> 2 missing.
        assert!(rw.accept(9));
        assert_eq!(rw.lost_packets(), 2);

        // Out-of-order arrival of seq 7 fills one gap.
        assert!(rw.accept(7));
        assert_eq!(rw.lost_packets(), 1);

        // Duplicate replay does not change accepted count.
        assert!(!rw.accept(7));
        assert_eq!(rw.lost_packets(), 1);
    }
}
