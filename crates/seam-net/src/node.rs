use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use rand::RngCore;
use seam_proto::{
    HostId, HostInfo, JoinReply, MemberRejectReason, Message, Motion, Os, SpaceState,
    PROTOCOL_VERSION,
};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

#[cfg(feature = "input-bench")]
use crate::input_trace::{self, Stage};
use crate::datagram::{DatagramHandler, DatagramLane};
use crate::discovery::{
    is_dialable_peer_addr, is_mdns_dialable_peer_addr, sort_preferred_addrs, DiscoveryHandle,
    MAX_DISCOVERED_ADDRS_PER_PEER,
};
use crate::membership::{
    sanitize_name, space_state_admit_member, space_state_has_member, verify_space_state,
    IpBackoffConfig, IpBackoffTracker, NodeIdentity, SpaceMembership, MAX_NAME_LEN,
    MAX_SPACE_MEMBERS,
};
use crate::stats::{
    BenchReport, LatencySummary, LinkTelemetry, PeerLinkMetrics, PeerLinkQuality,
    PeerLinkTelemetrySnapshot, PeerNetDiagnostics, RingRecorder, RttJitterTracker,
};
use crate::transport::{
    bind_listener, noise_handshake_initiator, noise_handshake_responder, HandshakeResult,
    NoiseReader, NoiseWriter, CONN_MODE_JOIN, CONN_MODE_MEMBER, DEFAULT_PORT, HANDSHAKE_TIMEOUT,
};
use crate::udp::{
    normalize_udp_target, BenchPongSample, UdpChannel, UdpFaultConfig, UdpPacket, UdpPeerRx,
    UdpPeerTx, UdpSessionKeys, DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL,
};
use crate::NetError;

mod lan;

#[cfg(all(test, feature = "input-bench"))]
pub(crate) mod connection_bench;

/// Default heartbeat Ping interval (250 ms).
pub const DEFAULT_PING_INTERVAL: Duration = Duration::from_millis(250);

/// Default peer inactivity timeout before declaring the peer dead (4000 ms).
///
/// Sized to ≥ 3 s (and reset by any received TCP or UDP traffic) so normal Wi-Fi jitter,
/// channel scans, or transient retransmissions never tear down a healthy Space link.
pub const DEFAULT_PEER_TIMEOUT: Duration = Duration::from_millis(4000);

/// Maximum number of concurrent pending inbound TCP handshakes accepted simultaneously.
pub const MAX_CONCURRENT_INBOUND_HANDSHAKES: usize = 8;

/// Maximum concurrent pending inbound TCP handshakes permitted from a single source IP.
pub const MAX_INBOUND_HANDSHAKES_PER_IP: usize = 2;

/// Capacity of the bounded `NetEvent` control queue per [`NetNode`].
const NET_EVENTS_QUEUE_CAP: usize = 1024;

/// Capacity of each peer's high-priority outbound TCP queue.
const PEER_HI_QUEUE_CAP: usize = 2048;

/// Capacity of each peer's low-priority outbound TCP queue.
const PEER_LO_QUEUE_CAP: usize = 256;

/// Maximum number of mDNS-discovered peer entries tracked simultaneously.
const MAX_DISCOVERED_PEERS: usize = MAX_SPACE_MEMBERS;

/// Maximum displays accepted from a peer's `Hello` metadata.
const MAX_DISPLAYS_PER_HOST: usize = 32;

/// Minimum interval between `Pong` replies to prevent `Ping` floods from filling `hi_tx`.
const MIN_PONG_REPLY_INTERVAL: Duration = Duration::from_millis(10);

/// Maximum outstanding unacknowledged `Ping` tokens tracked per peer connection.
const MAX_OUTSTANDING_PINGS: usize = 8;

/// Fixed-capacity tracker of outstanding `Ping` tokens so unsolicited or replayed `Pong` frames
/// cannot poison peer RTT, `BulkPacer`, or `udp_rx_seen` state (SEAM-08-15).
#[derive(Default)]
struct PendingPings {
    shadow: crate::gauges::Shadow,
    entries: [Option<(u64, Instant)>; MAX_OUTSTANDING_PINGS],
    next_slot: usize,
    last_t: Option<u64>,
}

impl PendingPings {
    fn record_ping(&mut self, conn_start: Instant, g: &crate::gauges::Gauges) -> u64 {
        let now = Instant::now();
        let mut t = now.saturating_duration_since(conn_start).as_micros() as u64;
        if let Some(prev) = self.last_t {
            if t <= prev {
                t = prev.saturating_add(1);
            }
        }
        self.last_t = Some(t);
        self.shadow.sent(t, now, g);
        self.entries[self.next_slot] = Some((t, now));
        self.next_slot = (self.next_slot + 1) % MAX_OUTSTANDING_PINGS;
        t
    }

    fn observe_pong(&mut self, t: u64, at: Instant, g: &crate::gauges::Gauges) -> Option<Instant> {
        let matched = self.consume_pong(t);
        self.shadow.reply(t, at, matched.is_some(), g);
        matched
    }

    fn consume_pong(&mut self, t: u64) -> Option<Instant> {
        for slot in &mut self.entries {
            if let Some((wire_t, sent_at)) = *slot {
                if wire_t == t {
                    *slot = None;
                    return Some(sent_at);
                }
            }
        }
        None
    }
}

/// Minimum interval between user-visible inbound wrong-code alerts to avoid UI spam.
pub const INBOUND_WRONG_CODE_COOLDOWN: Duration = Duration::from_secs(30);

/// Initial reconnect backoff after a failed dial or disconnect (fast Wi-Fi roaming recovery).
const RECONNECT_INITIAL_BACKOFF: Duration = Duration::from_millis(100);

/// Maximum reconnect backoff cap (short enough to recover promptly after Wi-Fi roaming).
const RECONNECT_MAX_BACKOFF: Duration = Duration::from_secs(2);

/// Per-address TCP connect timeout when cycling through multiple candidate addresses so a stale
/// pre-roam IP fails fast and immediately tries the fresh LAN address.
const DIAL_CONNECT_TIMEOUT: Duration = Duration::from_millis(1200);

/// Sentinel value indicating no Pong latency sample has been measured yet.
const LATENCY_UNSET: u64 = u64::MAX;

/// EWMA smoothing factor for RTT measurements (`0.3 * sample + 0.7 * prev`).
const EWMA_ALPHA: f64 = 0.3;

/// Configuration for starting a [`NetNode`].
#[derive(Debug, Clone)]
pub struct NetConfig {
    /// Local host identity, name, OS, and displays advertised in `Message::Hello`.
    pub host: HostInfo,
    /// Long-term X25519 + Ed25519 cryptographic install identity.
    pub identity: NodeIdentity,
    /// Space membership credentials, owner-signed `SpaceState`, member PSK, and optional join PSK.
    pub membership: SpaceMembership,
    /// TCP & UDP listening port (`DEFAULT_PORT` = 24800; `0` selects an ephemeral port).
    pub port: u16,
    /// Optional explicit bind address (e.g. `127.0.0.1:0` in tests). `None` binds dual-stack
    /// `[::]:port` with IPv4 fallback.
    pub bind_addr: Option<SocketAddr>,
    /// Whether to advertise and discover peers over mDNS (`_seam._tcp.local.`).
    pub enable_mdns: bool,
    /// Interval between heartbeat `Message::Ping` frames.
    pub ping_interval: Duration,
    /// Peer silence duration after which the connection is declared dead.
    pub peer_timeout: Duration,
    /// Interval between UDP keepalive datagrams while a peer link is active (default 100 ms).
    pub udp_keepalive_interval: Duration,
    /// Duration after link-up with pings flowing and zero UDP datagrams received by the peer
    /// before falling back to TCP for Motion (default 2 s).
    pub udp_fallback_timeout: Duration,
    /// Optional deterministic fault-injection configuration for testing UDP loss/reordering/blocking.
    pub udp_fault: UdpFaultConfig,
    /// Per-IP brute-force authentication backoff configuration.
    pub ip_backoff: IpBackoffConfig,
}

impl NetConfig {
    /// Create a default production configuration for `host`, `identity`, and `membership` on
    /// [`DEFAULT_PORT`].
    pub fn new(host: HostInfo, identity: NodeIdentity, membership: SpaceMembership) -> Self {
        Self {
            host,
            identity,
            membership,
            port: DEFAULT_PORT,
            bind_addr: None,
            enable_mdns: true,
            ping_interval: DEFAULT_PING_INTERVAL,
            peer_timeout: DEFAULT_PEER_TIMEOUT,
            udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
            udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
            udp_fault: UdpFaultConfig::default(),
            ip_backoff: IpBackoffConfig::default(),
        }
    }
}

/// High-priority vs low-priority TCP message classification.
///
/// Input and focus/control messages (`Focus`, `FocusGrant`, `FocusTake`, `SpaceOptions`,
/// `ReleaseAll`, `Motion`, `MouseButton`, `Scroll`, `Key`, `KeyRepeat`, `Ping`, `Pong`, `Hello`)
/// always preempt bulk messages (`Displays`, `Layout`, `Clipboard`) inside the per-peer writer task.
#[inline]
pub fn is_high_priority(msg: &Message) -> bool {
    !matches!(
        msg,
        Message::Displays { .. }
            | Message::Layout(_)
            | Message::TopologyLayout { .. }
            | Message::Clipboard { .. }
            | Message::ClipboardBulkEndpoint { .. }
            | Message::ClipboardOffer(_)
            | Message::FileDragPicture { .. }
    )
}

/// Returns `true` for latency-sensitive focus/input messages routed directly to the optional
/// fast-path input handler from each peer's reader task.
#[inline]
pub fn is_input_message(msg: &Message) -> bool {
    matches!(
        msg,
        Message::Availability { .. }
            | Message::Focus { .. }
            | Message::FocusGrant { .. }
            | Message::FocusTake { .. }
            | Message::ReleaseAll
            | Message::Motion(_)
            | Message::MouseButton { .. }
            | Message::Scroll { .. }
            | Message::Key { .. }
            | Message::KeyRepeat { .. }
            | Message::FileDragStart { .. }
    )
}

/// Fast-path input/focus event delivered directly from a peer's UDP/TCP reader or lifecycle path
/// when a handler is registered via [`NetNode::start_with_input_handler`].
#[derive(Debug, Clone)]
pub enum NetInputEvent {
    /// Peer link became active; delivered synchronously BEFORE any messages from this peer so
    /// fast-path route tables are always populated ahead of the first incoming `Focus` or input.
    Connected { os: Os, sender: PeerHandle },
    /// Incoming cumulative relative motion sample (normally from the dedicated UDP RX thread).
    Motion(Motion),
    /// Incoming fast-path TCP focus or input protocol message.
    Message(Message),
    /// A UDP keepalive of the peer arrived: its arrival time minus the time the peer stamped
    /// on it, each on its own clock, in microseconds (the one-way delay plus a constant).
    /// Keepalives flow only while the peer sends nothing else over UDP.
    LinkDelay { offset_us: i64 },
    /// The peer's active link closed or was replaced; release all inputs held by this peer
    /// immediately so no key or button can remain stuck.
    ConnectionLost,
    /// The peer's control stream has brought nothing for [`HELD_KEY_GUARD_ENV`]'s time (1 s by
    /// default) while the link is still up: a key release cannot arrive either. Sent once per
    /// silence.
    ControlSilent,
}

type InputHandler = Arc<dyn Fn(HostId, NetInputEvent, Option<crate::gauges::Receipt>) + Send + Sync>;

/// Cheap, cloneable, lock-free handle for sending messages (TCP reliable + UDP coalesced motion)
/// to a single connected peer and reading its live EWMA latency. Safe to call directly from
/// non-async OS input hook threads.
#[derive(Clone)]
pub struct PeerHandle {
    host_id: HostId,
    conn_id: u64,
    os: Os,
    hi_tx: mpsc::Sender<(Instant, Message)>,
    lo_tx: mpsc::Sender<(Instant, Message)>,
    udp_tx: Arc<UdpPeerTx>,
    udp_rx: Arc<UdpPeerRx>,
    tcp_motion_pending: Arc<Mutex<Option<(Instant, Motion)>>>,
    tcp_motion_notify: Arc<Notify>,
    ewma_us: Arc<AtomicU64>,
    rtt_jitter: Arc<Mutex<RttJitterTracker>>,
    metrics: Arc<PeerLinkMetrics>,
}

impl std::fmt::Debug for PeerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerHandle")
            .field("host_id", &self.host_id)
            .field("conn_id", &self.conn_id)
            .field("os", &self.os)
            .field("latency_ms", &self.latency_ms())
            .field("udp_active", &self.is_udp_active())
            .finish()
    }
}

impl PeerHandle {
    /// Enqueue reliable TCP `msg` onto the peer's dedicated writer task (priority-routed,
    /// non-blocking, bounded).
    #[inline]
    pub fn send(&self, msg: Message) -> Result<(), NetError> {
        #[cfg(feature = "input-bench")]
        input_trace::message(Stage::Enqueue, &msg);
        #[cfg(all(test, feature = "input-bench"))]
        connection_bench::control_mark(&msg, connection_bench::ControlStage::Enqueue, Instant::now);
        // Multipath: key, button and scroll events are numbered in stream order and may also
        // leave as datagrams; focus messages are counted so that no event overtakes one.
        let res = if self.udp_tx.multipath && crate::multipath::is_tracked(&msg) {
            // Locked across the enqueue: the numbering must match the order in the stream.
            let mut lane = self.udp_tx.reliable_tx.lock().unwrap_or_else(|e| e.into_inner());
            let class = lane.classify(&msg);
            let encoded = (class == crate::multipath::Class::Event
                && self.udp_tx.live_paths() > 0)
                .then(|| seam_proto::encode_message(&msg).ok())
                .flatten();
            let noted = msg.clone();
            let res = self.hi_tx.try_send((Instant::now(), msg));
            let datagram = if res.is_ok() { lane.queued(&noted, class, encoded) } else { None };
            drop(lane);
            if let Some(payload) = datagram {
                self.udp_tx.enqueue_reliable(payload);
            }
            res
        } else {
            let queued = (Instant::now(), msg);
            if is_high_priority(&queued.1) {
                self.hi_tx.try_send(queued)
            } else {
                self.lo_tx.try_send(queued)
            }
        };
        match res {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(NetError::NotConnected(self.host_id)),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.metrics.record_tx_drop();
                Err(NetError::Io(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "peer outbound TCP queue full",
                )))
            }
        }
    }

    /// Send a cumulative [`Motion`] sample to this peer with zero-delay coalescing (latest `cum`
    /// wins). Routes over the encrypted UDP datagram channel by default, or seamlessly over TCP
    /// if UDP has been detected blocked (`is_udp_fallback() == true`).
    #[inline]
    pub fn send_motion(&self, motion: Motion) -> Result<(), NetError> {
        #[cfg(feature = "input-bench")]
        input_trace::mark(Stage::Enqueue, motion.seq);
        if self.hi_tx.is_closed() {
            return Err(NetError::NotConnected(self.host_id));
        }
        if self.udp_tx.is_fallback_active() {
            {
                let mut slot = self
                    .tcp_motion_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                match slot.as_mut() {
                    Some((_, existing)) => *existing = motion,
                    None => *slot = Some((Instant::now(), motion)),
                }
            }
            self.tcp_motion_notify.notify_one();
        } else {
            self.udp_tx.enqueue_motion(motion);
        }
        Ok(())
    }

    /// Peer's host ID.
    #[inline]
    pub fn host_id(&self) -> HostId {
        self.host_id
    }

    /// Monotonically increasing per-node connection generation ID for this peer link.
    #[inline]
    pub fn conn_id(&self) -> u64 {
        self.conn_id
    }

    /// Peer's operating system.
    #[inline]
    pub fn os(&self) -> Os {
        self.os
    }

    /// Latest EWMA round-trip latency in milliseconds, or `None` before the first Pong arrives.
    #[inline]
    pub fn latency_ms(&self) -> Option<f64> {
        let us = self.ewma_us.load(Ordering::Relaxed);
        if us == LATENCY_UNSET {
            None
        } else {
            Some(us as f64 / 1000.0)
        }
    }

    /// Returns `true` when the peer has confirmed receiving our authenticated UDP datagrams
    /// (via TCP `Ping`/`Pong` `udp_rx_seen`) and TCP fallback is not active.
    #[inline]
    pub fn is_udp_active(&self) -> bool {
        self.udp_tx.is_udp_active()
    }

    /// Whether the local AF41 audio send socket was opened. Check `is_udp_active` separately
    /// for the current peer's UDP reachability.
    #[inline]
    pub fn is_audio_available(&self) -> bool {
        self.udp_tx.audio_available
    }

    /// Multipath prototype: further network paths to this peer that work right now, besides
    /// the one the connection was made over. Zero while `SEAM_MULTIPATH` is off.
    #[inline]
    pub fn live_paths(&self) -> usize {
        self.udp_tx.live_paths()
    }

    /// Multipath prototype: datagrams and bytes sent over further paths so far.
    #[inline]
    pub fn path_tx_counters(&self) -> (u64, u64) {
        self.udp_tx.path_tx_counters()
    }

    /// Returns `true` when this peer has fallen back to sending `Motion` over TCP.
    #[inline]
    pub fn is_udp_fallback(&self) -> bool {
        self.udp_tx.is_fallback_active()
    }

    /// Send an encrypted application datagram on `lane` directly over this peer's UDP session
    /// without sharing any send queue with input motion.
    #[inline]
    pub fn send_datagram(&self, lane: DatagramLane, payload: &[u8]) -> Result<(), NetError> {
        if self.hi_tx.is_closed() {
            return Err(NetError::NotConnected(self.host_id));
        }
        self.udp_tx.send_datagram(lane, payload)
    }

    /// Send live audio only while the source capture deadline can still be met.
    pub fn send_audio_before(&self, payload: &[u8], deadline: Instant) -> Result<(), NetError> {
        if self.hi_tx.is_closed() {
            return Err(NetError::NotConnected(self.host_id));
        }
        self.udp_tx.enqueue_audio_before(payload, Some(deadline))
    }

    /// Snapshot live path quality metrics (`rttMs`, `jitterMs`, `lossPct`, `transport`) for UI display.
    pub fn link_quality(&self) -> PeerLinkQuality {
        let rtt_ms = self.latency_ms().map(|ms| (ms * 10.0).round() / 10.0);
        let jitter_ms = self
            .rtt_jitter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jitter_ms();
        let loss_pct = self.udp_rx.loss_pct();
        let transport = if self.is_udp_active() {
            "udp"
        } else if self.is_udp_fallback() {
            "tcp-fallback"
        } else {
            "connecting"
        }
        .to_string();
        PeerLinkQuality {
            rtt_ms,
            jitter_ms,
            loss_pct,
            transport,
        }
    }

    /// Cumulative outgoing UDP `(packets, bytes)` transmitted to this peer.
    #[inline]
    pub fn udp_tx_counters(&self) -> (u64, u64) {
        self.udp_tx.tx_counters()
    }

    /// Cumulative incoming authenticated UDP `(packets, bytes)` received from this peer.
    #[inline]
    pub fn udp_rx_counters(&self) -> (u64, u64) {
        self.udp_rx.rx_counters()
    }
}

/// Tests: the far end of a [`PeerHandle`] that has no network behind it. What is sent through the
/// handle waits here until the test takes it.
#[cfg(feature = "test-links")]
pub struct UnconnectedPeer {
    hi_rx: mpsc::Receiver<(Instant, Message)>,
    lo_rx: mpsc::Receiver<(Instant, Message)>,
    udp_tx: Arc<UdpPeerTx>,
}

#[cfg(feature = "test-links")]
impl UnconnectedPeer {
    /// The next message of the control stream, in the order the writer would send it.
    pub fn next_message(&mut self) -> Option<Message> {
        self.hi_rx.try_recv().or_else(|_| self.lo_rx.try_recv()).ok().map(|(_, message)| message)
    }

    /// The motion that would go out with the next datagram.
    pub fn next_motion(&self) -> Option<Motion> {
        self.udp_tx.take_pending_motion()
    }
}

#[cfg(feature = "test-links")]
impl PeerHandle {
    pub fn unconnected(host_id: HostId, conn_id: u64, os: Os) -> (Self, UnconnectedPeer) {
        let (hi_tx, hi_rx) = mpsc::channel(PEER_HI_QUEUE_CAP);
        let (lo_tx, lo_rx) = mpsc::channel(PEER_LO_QUEUE_CAP);
        let metrics = Arc::new(PeerLinkMetrics::new());
        let (udp_tx, udp_rx) = crate::udp::unconnected_pair(host_id, conn_id, Arc::clone(&metrics));
        let handle = Self {
            host_id,
            conn_id,
            os,
            hi_tx,
            lo_tx,
            udp_tx: Arc::clone(&udp_tx),
            udp_rx,
            tcp_motion_pending: Arc::default(),
            tcp_motion_notify: Arc::default(),
            ewma_us: Arc::new(AtomicU64::new(LATENCY_UNSET)),
            rtt_jitter: Arc::default(),
            metrics,
        };
        (handle, UnconnectedPeer { hi_rx, lo_rx, udp_tx })
    }
}

/// Events emitted by [`NetNode`] to the daemon engine.
#[derive(Debug, Clone)]
pub enum NetEvent {
    /// A peer completed the Noise `XXpsk3` handshake, static-key membership check, and `Hello`.
    PeerConnected {
        host: HostInfo,
        addr: SocketAddr,
        remote_static_pub: [u8; 32],
        sender: PeerHandle,
    },
    /// A previously connected peer disconnected or timed out on heartbeat.
    PeerDisconnected {
        host_id: HostId,
        conn_id: u64,
        timed_out: bool,
        reason: String,
    },
    /// An existing peer connection was replaced by a newer link; queued messages on the replaced
    /// link may have been dropped, so receivers must release any inputs held by `host_id`.
    PeerLinkReplaced { host_id: HostId },
    /// An application-level protocol message arrived from `from` (Ping/Pong/Hello/SpaceState are
    /// handled internally).
    Message { from: HostId, message: Message },
    /// An authenticated encrypted UDP datagram arrived on a secondary lane (e.g.
    /// [`DatagramLane::Audio`]) when no dedicated callback was installed via
    /// [`NetNode::set_datagram_handler`].
    Datagram {
        from: HostId,
        lane: DatagramLane,
        payload: Vec<u8>,
    },
    /// A verified newer owner-signed `SpaceState` took effect (either locally on owner admission
    /// or replicated from a peer).
    SpaceStateUpdated(SpaceState),
    /// A verified owner-signed `SpaceState` proves this computer's static key was removed from
    /// the Space; the engine must leave the Space and show the `"removed"` notice.
    RemovedFromSpace(SpaceState),
    /// A dial or inbound handshake failed (e.g. wrong credentials, version mismatch).
    DialError {
        addr: SocketAddr,
        /// Set for a version mismatch when the signed membership verifies the peer's identity.
        host_id: Option<HostId>,
        error: String,
        /// The address did not answer a background reconnect attempt, which is normal while that
        /// computer is off or asleep. The dial loop keeps retrying, so this is not worth showing.
        unreachable: bool,
    },
}

impl NetEvent {
    fn dial_error(addr: SocketAddr, err: NetError) -> Self {
        let host_id = match &err {
            NetError::VersionMismatch { host_id, .. } => *host_id,
            _ => None,
        };
        Self::DialError {
            addr,
            host_id,
            error: err.to_string(),
            unreachable: false,
        }
    }
}

struct ActivePeer {
    conn_id: u64,
    is_canonical: bool,
    is_outbound: bool,
    local_endpoint: Option<(IpAddr, u32)>,
    remote_ip: IpAddr,
    remote_port: u16,
    host: HostInfo,
    static_pub: [u8; 32],
    sender: PeerHandle,
    udp_rx_session_id: u32,
    udp_tx: Arc<UdpPeerTx>,
    udp_rx: Arc<UdpPeerRx>,
    rtt_recorder: Arc<Mutex<RingRecorder>>,
    rtt_jitter: Arc<Mutex<RttJitterTracker>>,
    metrics: Arc<PeerLinkMetrics>,
    connected_at: Instant,
    last_rx_ms: Arc<AtomicU64>,
    ewma_us: Arc<AtomicU64>,
    /// Per-connection gate serialized with `peer_reader_loop` and `udp_rx_loop` so a
    /// dying/replaced link can never inject an input event after `ConnectionLost` is delivered.
    alive: Arc<Mutex<bool>>,
    cancel: Arc<Notify>,
    evict_msg: Arc<Mutex<Option<Message>>>,
    evict_notify: Arc<Notify>,
    reader_task: tokio::task::JoinHandle<()>,
    writer_task: tokio::task::JoinHandle<()>,
    ping_task: tokio::task::JoinHandle<()>,
}

impl ActivePeer {
    /// Returns `true` if this link has completed at least one heartbeat RTT sample and received
    /// traffic within `peer_timeout`.
    fn is_healthy(&self, peer_timeout: Duration) -> bool {
        if self.ewma_us.load(Ordering::Relaxed) == LATENCY_UNSET {
            return false;
        }
        let elapsed_ms = self.connected_at.elapsed().as_millis() as u64;
        let last_rx = self.last_rx_ms.load(Ordering::Relaxed);
        elapsed_ms.saturating_sub(last_rx) < peer_timeout.as_millis() as u64
    }

    fn abort(&self, udp: &UdpChannel) {
        udp.unregister_peer(self.udp_rx_session_id, &self.udp_tx);
        self.cancel.notify_waiters();
        self.reader_task.abort();
        self.writer_task.abort();
        self.ping_task.abort();
    }

    /// Mark the link dead, unregister UDP, abort its tasks, and notify the fast-path
    /// `input_handler` (if any) so held inputs from this peer are released synchronously before
    /// any replacement link starts.
    fn terminate_and_release(&self, udp: &UdpChannel, input_handler: Option<&InputHandler>) {
        {
            let mut alive = self.alive.lock().unwrap_or_else(|e| e.into_inner());
            *alive = false;
        }
        self.abort(udp);
        if let Some(handler) = input_handler {
            handler(self.host.id, NetInputEvent::ConnectionLost, None);
        }
    }

    /// Evict a removed/unauthorized peer immediately from input processing while allowing its
    /// writer task to flush one final `final_msg` (e.g. `MemberRejected`) before closing TCP.
    fn evict_with_final_message(
        &self,
        udp: &UdpChannel,
        input_handler: Option<&InputHandler>,
        final_msg: Option<Message>,
    ) {
        {
            let mut alive = self.alive.lock().unwrap_or_else(|e| e.into_inner());
            *alive = false;
        }
        udp.unregister_peer(self.udp_rx_session_id, &self.udp_tx);
        self.reader_task.abort();
        self.ping_task.abort();
        if let Some(handler) = input_handler {
            handler(self.host.id, NetInputEvent::ConnectionLost, None);
        }
        if let Some(msg) = final_msg {
            *self.evict_msg.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg);
            self.evict_notify.notify_one();
        } else {
            self.cancel.notify_waiters();
            self.writer_task.abort();
        }
    }
}

struct InboundIpGuard {
    shared: Arc<SharedState>,
    ip: IpAddr,
}

impl Drop for InboundIpGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.shared.inflight_handshakes_by_ip.lock() {
            if let Some(count) = map.get_mut(&self.ip) {
                if *count <= 1 {
                    map.remove(&self.ip);
                } else {
                    *count -= 1;
                }
            }
        }
    }
}

struct PeerDialerWake {
    /// Local lifecycle signal (disconnect / eviction): wakes immediately and resets backoff.
    lifecycle: Notify,
    /// Unauthenticated mDNS candidate hint: never resets backoff.
    mdns_hint: Notify,
}

struct SharedState {
    rt_handle: tokio::runtime::Handle,
    local_host: RwLock<HostInfo>,
    local_id: HostId,
    identity: NodeIdentity,
    membership: RwLock<SpaceMembership>,
    /// Owner-only set of removed member Noise static public keys refused on `CONN_MODE_JOIN`
    /// even when `allow_joins` is re-enabled, until explicitly cleared by the owner.
    revoked_static_pubs: RwLock<HashSet<[u8; 32]>>,
    ip_backoff: Mutex<IpBackoffTracker>,
    ping_interval: Duration,
    peer_timeout: Duration,
    /// How long the control stream may bring nothing while datagrams keep the link alive.
    control_timeout: Option<Duration>,
    /// How long the control stream may bring nothing before held keys that repeat are let go.
    held_key_guard: Option<Duration>,
    /// The head start each address of a peer gets over the next one when it is dialled.
    dial_stagger: Option<Duration>,
    dial_lan: Option<lan::Registry>,
    udp_fallback_timeout: Duration,
    udp: Arc<UdpChannel>,
    events_tx: mpsc::Sender<NetEvent>,
    input_handler: Option<InputHandler>,
    peers: RwLock<HashMap<HostId, ActivePeer>>,
    next_conn_id: AtomicU64,
    /// Caps concurrent pending inbound handshakes so port scans cannot exhaust tasks/memory.
    inbound_handshake_sem: Arc<Semaphore>,
    /// Per-source-IP concurrent pending inbound handshake counter (prevents single-IP starvation).
    inflight_handshakes_by_ip: Mutex<HashMap<IpAddr, usize>>,
    /// Rate-limits user-visible inbound wrong-code alerts to at most once per 30 s.
    last_wrong_code_alert: Mutex<Option<Instant>>,
    /// Discovered peer addresses updated by mDNS (strictly restricted to signed Space members).
    discovered_addrs: Mutex<HashMap<HostId, Vec<SocketAddr>>>,
    /// Latest mDNS-advertised address set per member (used to detect true IP roaming without
    /// treating multi-homed peers' secondary addresses as a path change).
    latest_mdns_addrs: Mutex<HashMap<HostId, Vec<SocketAddr>>>,
    /// Last outbound authenticated listening address per member (pinned first across mDNS merges).
    last_auth_addrs: Mutex<HashMap<HostId, SocketAddr>>,
    /// Active per-peer / per-manual-addr dialer tasks.
    dialer_tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// Set of peer IDs that already have a running discovery dialer.
    active_peer_dialers: Mutex<HashMap<HostId, Arc<PeerDialerWake>>>,
    /// A manual dialler leaves an address to discovery's dialler when that one has it too.
    dial_once: bool,
    /// Set of manual SocketAddrs that already have a running dialer.
    active_manual_dialers: Mutex<HashMap<SocketAddr, Arc<Notify>>>,
    shutdown: AtomicBool,
    shutdown_notify: Notify,
}

impl SharedState {
    fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    fn local_host_snapshot(&self) -> HostInfo {
        self.local_host.read().expect("local_host lock").clone()
    }

    fn is_authorized_member_id(&self, peer_id: HostId) -> bool {
        let m = self.membership.read().expect("membership lock");
        m.space_state.members.iter().any(|mem| mem.host_id == peer_id)
    }

    fn try_acquire_inbound_ip(self: &Arc<Self>, raw_ip: IpAddr) -> Option<InboundIpGuard> {
        let ip = IpBackoffTracker::normalize_ip(raw_ip);
        let mut map = self
            .inflight_handshakes_by_ip
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let count = map.entry(ip).or_insert(0);
        if *count >= MAX_INBOUND_HANDSHAKES_PER_IP {
            return None;
        }
        *count += 1;
        Some(InboundIpGuard {
            shared: Arc::clone(self),
            ip,
        })
    }

    /// Deliver a lifecycle `NetEvent` reliably without blocking synchronous callers: tries
    /// immediate enqueue and falls back to an async task if the bounded channel is temporarily full.
    fn send_lifecycle_event(&self, ev: NetEvent) {
        if let Err(mpsc::error::TrySendError::Full(ev)) = self.events_tx.try_send(ev) {
            let tx = self.events_tx.clone();
            self.rt_handle.spawn(async move {
                let _ = tx.send(ev).await;
            });
        }
    }

    /// Best-effort delivery for non-critical diagnostic/alert events (drops if queue is full).
    fn send_best_effort_event(&self, ev: NetEvent) {
        let _ = self.events_tx.try_send(ev);
    }

    fn record_authenticated_addr(&self, peer_id: HostId, addr: SocketAddr) {
        {
            let mut auth = self
                .last_auth_addrs
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            auth.insert(peer_id, addr);
        }
        let mut map = self
            .discovered_addrs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = map.get(&peer_id).cloned() {
            let merged =
                merge_peer_addrs(&existing, &[], Some(addr), MAX_DISCOVERED_ADDRS_PER_PEER);
            map.insert(peer_id, merged);
        }
    }

    /// Whether the dialler that discovery started for `peer_id` already dials `addr`. A peer
    /// that was joined at an address and is then discovered at the same one has two diallers,
    /// and a drop wakes both: both connect, and the second connection replaces the first a
    /// moment after it came up.
    fn discovery_dials(&self, peer_id: HostId, addr: SocketAddr) -> bool {
        self.dial_once
            && self
                .active_peer_dialers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(&peer_id)
            && self
                .discovered_addrs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&peer_id)
                .is_some_and(|addrs| addrs.contains(&addr))
    }

    fn wake_dialers_for(&self, peer_id: HostId) {
        if let Ok(guard) = self.active_peer_dialers.lock() {
            if let Some(w) = guard.get(&peer_id) {
                w.lifecycle.notify_one();
            }
        }
        if let Ok(guard) = self.active_manual_dialers.lock() {
            for n in guard.values() {
                n.notify_one();
            }
        }
    }
}

/// Advertise the code's discovery tag (TXT `jt`) over mDNS only on the Space owner. It stays
/// advertised while joining is closed, so that a joiner reaches the owner and is told "closed"
/// or "removed" (both only after it proved the join secret) instead of finding nothing. The tag
/// is four bytes of a slow hash of the code: it narrows a search, it cannot confirm a code.
fn advertised_join_tag(m: &SpaceMembership) -> Option<String> {
    if m.is_owner {
        m.join_code_tag_hex.clone()
    } else {
        None
    }
}

/// Active Seam network mesh node (TCP + Noise `XXpsk3` + encrypted UDP motion + mDNS + heartbeat).
pub struct NetNode {
    local_addr: SocketAddr,
    shared: Arc<SharedState>,
    accept_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    discovery_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    discovery: Mutex<Option<DiscoveryHandle>>,
}

impl NetNode {
    /// Bind the TCP & UDP listeners, optionally start mDNS discovery, and begin accepting peers.
    ///
    /// All application messages (including input messages and UDP Motion) are delivered on the
    /// returned `NetEvent` channel.
    pub async fn start(
        config: NetConfig,
    ) -> Result<(Self, mpsc::Receiver<NetEvent>), NetError> {
        Self::start_internal(config, None).await
    }

    /// Bind the TCP & UDP listeners, optionally start mDNS discovery, and route latency-sensitive
    /// focus/input messages (`Focus`, `FocusGrant`, `FocusTake`, `ReleaseAll`, `Motion`,
    /// `MouseButton`, `Scroll`, `Key`, `KeyRepeat`) plus synchronous `Connected`/`ConnectionLost`
    /// signals directly to `on_input` from each peer's UDP/TCP reader path, bypassing the control
    /// `NetEvent` queue.
    pub async fn start_with_input_handler<F>(
        config: NetConfig,
        on_input: F,
    ) -> Result<(Self, mpsc::Receiver<NetEvent>), NetError>
    where
        F: Fn(HostId, NetInputEvent) + Send + Sync + 'static,
    {
        Self::start_with_timed_input_handler(config, move |from, event, _| on_input(from, event)).await
    }

    /// Like start_with_input_handler, passing local timing separately from wire messages.
    pub async fn start_with_timed_input_handler<F>(
        config: NetConfig,
        on_input: F,
    ) -> Result<(Self, mpsc::Receiver<NetEvent>), NetError>
    where
        F: Fn(HostId, NetInputEvent, Option<crate::gauges::Receipt>) + Send + Sync + 'static,
    {
        Self::start_internal(config, Some(Arc::new(on_input))).await
    }

    async fn start_internal(
        config: NetConfig,
        input_handler: Option<InputHandler>,
    ) -> Result<(Self, mpsc::Receiver<NetEvent>), NetError> {
        let listener = bind_listener(config.bind_addr, config.port)?;
        let local_addr = listener.local_addr()?;

        let (events_tx, events_rx) = mpsc::channel(NET_EVENTS_QUEUE_CAP);
        let local_id = config.host.id;

        // Start dedicated high-priority UDP motion/keepalive/bench channel on the SAME port as TCP.
        let udp_cb_handler = input_handler.clone();
        // Multipath: an early key datagram goes to the same handler as the stream's copy
        // would. Without a handler the stream delivers through an async queue, where the two
        // could not be kept in order, so datagram copies are then ignored.
        let udp_reliable: Option<crate::udp::TimedReliable> =
            input_handler.clone().map(|handler| {
                Arc::new(move |from, message, receipt| handler(from, NetInputEvent::Message(message), receipt))
                    as crate::udp::TimedReliable
            });
        let udp_cb_events = events_tx.clone();
        let udp_dg_events = events_tx.clone();
        let udp = Arc::new(UdpChannel::start_timed(
            local_addr,
            config.bind_addr,
            config.udp_keepalive_interval,
            config.udp_fault,
            Arc::new(move |from, motion, receipt| {
                if let Some(ref handler) = udp_cb_handler {
                    handler(from, NetInputEvent::Motion(motion), receipt);
                } else {
                    let _ = udp_cb_events.try_send(NetEvent::Message {
                        from,
                        message: Message::Motion(motion),
                    });
                }
            }),
            udp_reliable,
            Some(Arc::new(move |from, lane, payload| {
                let _ = udp_dg_events.try_send(NetEvent::Datagram {
                    from,
                    lane,
                    payload,
                });
            })),
        )?);

        if let Some(handler) = input_handler.clone() {
            udp.set_keepalive_handler(Some(Arc::new(move |from, offset_us| {
                handler(from, NetInputEvent::LinkDelay { offset_us }, None);
            })));
        }

        let space_tag_hex = config.membership.space_tag_hex();
        let join_code_tag_hex = advertised_join_tag(&config.membership);
        let is_owner = config.membership.is_owner;

        let shared = Arc::new(SharedState {
            rt_handle: tokio::runtime::Handle::current(),
            local_host: RwLock::new(config.host.clone()),
            local_id,
            identity: config.identity,
            membership: RwLock::new(config.membership),
            revoked_static_pubs: RwLock::new(HashSet::new()),
            ip_backoff: Mutex::new(IpBackoffTracker::new(config.ip_backoff)),
            ping_interval: config.ping_interval,
            peer_timeout: config.peer_timeout,
            control_timeout: control_stall_limit(
                config.peer_timeout,
                config.ping_interval,
                std::env::var(CONTROL_TIMEOUT_ENV).ok().as_deref(),
            ),
            held_key_guard: held_key_guard(
                config.ping_interval,
                std::env::var(HELD_KEY_GUARD_ENV).ok().as_deref(),
            ),
            dial_stagger: dial_stagger(std::env::var(DIAL_STAGGER_ENV).ok().as_deref()),
            dial_lan: lan::enabled(std::env::var("SEAM_DIAL_LAN").ok().as_deref()).then(lan::Registry::default),
            udp_fallback_timeout: config.udp_fallback_timeout,
            udp,
            events_tx,
            input_handler,
            peers: RwLock::new(HashMap::new()),
            next_conn_id: AtomicU64::new(1),
            inbound_handshake_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_INBOUND_HANDSHAKES)),
            inflight_handshakes_by_ip: Mutex::new(HashMap::new()),
            last_wrong_code_alert: Mutex::new(None),
            discovered_addrs: Mutex::new(HashMap::new()),
            latest_mdns_addrs: Mutex::new(HashMap::new()),
            last_auth_addrs: Mutex::new(HashMap::new()),
            dialer_tasks: Mutex::new(Vec::new()),
            active_peer_dialers: Mutex::new(HashMap::new()),
            dial_once: std::env::var_os(DIAL_TWICE_ENV).is_none(),
            active_manual_dialers: Mutex::new(HashMap::new()),
            shutdown: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
        });

        // Spawn TCP accept loop.
        let accept_shared = Arc::clone(&shared);
        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = accept_shared.shutdown_notify.notified() => break,
                    res = listener.accept() => {
                        match res {
                            Ok((stream, addr)) => {
                                // Enforce per-IP brute-force backoff BEFORE allocating handshake resources.
                                let blocked_wait = {
                                    let mut tracker = accept_shared
                                        .ip_backoff
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner());
                                    tracker.check(addr.ip(), Instant::now()).err()
                                };
                                if let Some(wait) = blocked_wait {
                                    tracing::debug!(
                                        %addr,
                                        wait_ms = wait.as_millis(),
                                        "dropping inbound TCP connection: per-IP backoff active"
                                    );
                                    drop(stream);
                                    continue;
                                }

                                let Ok(permit) = Arc::clone(&accept_shared.inbound_handshake_sem)
                                    .try_acquire_owned()
                                else {
                                    tracing::debug!(
                                        %addr,
                                        max = MAX_CONCURRENT_INBOUND_HANDSHAKES,
                                        "dropping inbound TCP connection: concurrent handshake cap reached"
                                    );
                                    drop(stream);
                                    continue;
                                };
                                let Some(ip_guard) = accept_shared.try_acquire_inbound_ip(addr.ip()) else {
                                    tracing::debug!(
                                        %addr,
                                        max_per_ip = MAX_INBOUND_HANDSHAKES_PER_IP,
                                        "dropping inbound TCP connection: per-IP concurrent handshake cap reached"
                                    );
                                    drop(permit);
                                    drop(stream);
                                    continue;
                                };
                                let st = Arc::clone(&accept_shared);
                                tokio::spawn(async move {
                                    match handle_inbound_connection(st.clone(), stream, addr, permit, ip_guard).await {
                                        Ok(
                                            ConnectOutcome::Installed(_)
                                            | ConnectOutcome::Deduplicated(_),
                                        ) => {
                                            st.ip_backoff
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .record_success(addr.ip());
                                        }
                                        Ok(ConnectOutcome::JoinAdmitted) => {
                                            st.ip_backoff
                                                .lock()
                                                .unwrap_or_else(|e| e.into_inner())
                                                .record_join_success(addr.ip());
                                        }
                                        // A join attempt is counted against the limits when it is
                                        // admitted (`begin_join`), not here (SEAM-08-23).
                                        Ok(ConnectOutcome::JoinRejected) => {}
                                        Ok(ConnectOutcome::Shutdown) => {}
                                        Err((err, is_join_mode)) => {
                                            tracing::debug!(
                                                %addr,
                                                error = %err,
                                                "inbound peer handshake failed"
                                            );
                                            if matches!(
                                                err,
                                                NetError::WrongSpaceCode(_)
                                                    | NetError::HandshakeFailed(_)
                                                    | NetError::PeerRejected(_)
                                                    | NetError::Crypto(_)
                                                    | NetError::Proto(_)
                                                    | NetError::FrameTooLarge { .. }
                                                    | NetError::VersionMismatch { .. }
                                            ) {
                                                // A join attempt was already counted when it was
                                                // admitted (`begin_join`, SEAM-08-23).
                                                let backoff = if is_join_mode {
                                                    None
                                                } else {
                                                    st.ip_backoff
                                                        .lock()
                                                        .unwrap_or_else(|e| e.into_inner())
                                                        .record_failure(addr.ip(), Instant::now())
                                                };
                                                if let Some(dur) = backoff {
                                                    tracing::warn!(
                                                        %addr,
                                                        backoff_ms = dur.as_millis(),
                                                        is_join_mode,
                                                        "authentication backoff engaged"
                                                    );
                                                }
                                            }
                                            if matches!(err, NetError::VersionMismatch { host_id: Some(_), .. }) {
                                                st.send_best_effort_event(NetEvent::dial_error(addr, err));
                                            } else if matches!(err, NetError::WrongSpaceCode(_)) {
                                                let should_alert = {
                                                    let mut last = st
                                                        .last_wrong_code_alert
                                                        .lock()
                                                        .expect("last_wrong_code_alert lock");
                                                    let now = Instant::now();
                                                    match *last {
                                                        Some(prev)
                                                            if now.duration_since(prev)
                                                                < INBOUND_WRONG_CODE_COOLDOWN =>
                                                        {
                                                            false
                                                        }
                                                        _ => {
                                                            *last = Some(now);
                                                            true
                                                        }
                                                    }
                                                };
                                                if should_alert {
                                                    st.send_best_effort_event(NetEvent::DialError {
                                                        addr,
                                                        host_id: None,
                                                        error: "Someone tried to join with a wrong code or password"
                                                            .to_string(),
                                                        unreachable: false,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                });
                            }
                            Err(err) => {
                                if accept_shared.is_shutdown() {
                                    break;
                                }
                                tracing::warn!(error = %err, "TCP accept error");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
        });

        // Optionally start mDNS advertisement + discovery.
        let (discovery, discovery_task) = if config.enable_mdns {
            let (disc_tx, mut disc_rx) = mpsc::channel(256);
            match DiscoveryHandle::start(
                &config.host,
                local_addr.port(),
                &space_tag_hex,
                join_code_tag_hex.as_deref(),
                is_owner,
                disc_tx,
            ) {
                Ok(handle) => {
                    let disc_shared = Arc::clone(&shared);
                    let task = tokio::spawn(async move {
                        while let Some(peer) = disc_rx.recv().await {
                            if disc_shared.is_shutdown() {
                                break;
                            }
                            apply_mdns_discovered_peer(&disc_shared, peer);
                        }
                    });
                    (Some(handle), Some(task))
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start mDNS discovery; manual connect still works");
                    (None, None)
                }
            }
        } else {
            (None, None)
        };

        Ok((
            Self {
                local_addr,
                shared,
                accept_task: Mutex::new(Some(accept_task)),
                discovery_task: Mutex::new(discovery_task),
                discovery: Mutex::new(discovery),
            },
            events_rx,
        ))
    }

    /// Actual bound local TCP socket address.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Actual bound local UDP socket address (shares port number with TCP).
    pub fn udp_local_addr(&self) -> SocketAddr {
        self.shared.udp.local_addr()
    }

    /// Register (or clear) a non-blocking handler for incoming authenticated UDP lane datagrams.
    pub fn set_datagram_handler(&self, handler: Option<DatagramHandler>) {
        self.shared.udp.set_datagram_handler(handler);
    }

    /// Send an encrypted UDP lane datagram directly to connected peer `to`.
    pub fn send_datagram(
        &self,
        to: HostId,
        lane: DatagramLane,
        payload: &[u8],
    ) -> Result<(), NetError> {
        let sender = {
            let peers = self.shared.peers.read().expect("peers lock");
            peers.get(&to).map(|p| p.sender.clone())
        };
        match sender {
            Some(s) => s.send_datagram(lane, payload),
            None => Err(NetError::NotConnected(to)),
        }
    }

    /// Returns `true` if `peer_id` is connected and bidirectional UDP is confirmed active.
    pub fn is_peer_udp_active(&self, peer_id: HostId) -> bool {
        let peers = self.shared.peers.read().expect("peers lock");
        peers
            .get(&peer_id)
            .is_some_and(|p| p.sender.is_udp_active())
    }

    /// Local host ID.
    pub fn host_id(&self) -> HostId {
        self.shared.local_id
    }

    /// Snapshot of the active [`SpaceMembership`] (including latest signed `SpaceState`).
    pub fn membership(&self) -> SpaceMembership {
        self.shared
            .membership
            .read()
            .expect("membership lock")
            .clone()
    }

    /// The `join=` tag this node currently puts in its mDNS record, if any. Loopback tests cannot
    /// run mDNS, so they use this to play the browse truthfully.
    #[doc(hidden)]
    pub fn advertised_join_tag_hex(&self) -> Option<String> {
        advertised_join_tag(&self.shared.membership.read().expect("membership lock"))
    }

    /// Replace the owner-side set of revoked static keys refused on `CONN_MODE_JOIN`.
    pub fn set_revoked_static_pubs(&self, keys: impl IntoIterator<Item = [u8; 32]>) {
        let mut set = self
            .shared
            .revoked_static_pubs
            .write()
            .expect("revoked_static_pubs lock");
        set.clear();
        set.extend(keys);
    }

    /// Add a removed member's static public key to the owner-side join denylist.
    pub fn revoke_static_pub(&self, key: [u8; 32]) {
        self.shared
            .revoked_static_pubs
            .write()
            .expect("revoked_static_pubs lock")
            .insert(key);
    }

    /// Remove a static public key from the owner-side join denylist so the owner can re-admit it.
    pub fn allow_revoked_static_pub(&self, key: [u8; 32]) {
        self.shared
            .revoked_static_pubs
            .write()
            .expect("revoked_static_pubs lock")
            .remove(&key);
    }

    /// Update the authoritative owner-signed [`SpaceState`] live, broadcast it to authorized
    /// peers, refresh mDNS `join=` advertisement (only advertised by the owner), and immediately evict any connected peers whose static key was removed (sending them
    /// `MemberRejected` with the signed state before closing).
    pub fn update_space_state(&self, new_state: SpaceState) {
        {
            let mut m = self.shared.membership.write().expect("membership lock");
            m.space_state = new_state.clone();
        }
        self.refresh_discovery_advertisement();
        evict_unauthorized_peers(&self.shared, &new_state);
        self.broadcast(&Message::SpaceState(new_state));
    }

    /// Owner-only live update of join credentials (`join_psk` + optional new mDNS `join` tag)
    /// and signed `SpaceState` (e.g. after `change_password` or `regenerate_code`). Existing
    /// member connections continue uninterrupted over `member_psk`.
    pub fn update_join_credentials(
        &self,
        new_join_psk: [u8; 32],
        new_code_tag_hex: String,
        new_state: SpaceState,
    ) {
        {
            let mut m = self.shared.membership.write().expect("membership lock");
            if m.is_owner {
                m.join_psk = Some(new_join_psk);
                m.join_code_tag_hex = Some(new_code_tag_hex);
            }
            m.space_state = new_state.clone();
        }
        self.refresh_discovery_advertisement();
        self.broadcast(&Message::SpaceState(new_state));
    }

    /// Hand this node a member's addresses as if mDNS had just announced them. Loopback tests
    /// cannot run mDNS; unlike a real announcement this also takes loopback addresses.
    #[doc(hidden)]
    pub fn inject_discovered_peer(&self, host_id: HostId, addrs: Vec<SocketAddr>) {
        apply_discovered_peer(
            &self.shared,
            crate::discovery::DiscoveredPeer {
                host_id,
                name: String::new(),
                os: None,
                version: PROTOCOL_VERSION,
                is_owner: false,
                addrs,
            },
            is_dialable_peer_addr,
        );
    }

    /// Peers with a live link, UDP sessions registered for them, and dial loops still running.
    /// For tests that look for leaks over many reconnects.
    #[doc(hidden)]
    pub fn debug_counts(&self) -> (usize, usize, usize) {
        let peers = self.shared.peers.read().map(|p| p.len()).unwrap_or(0);
        let dialers = self
            .shared
            .dialer_tasks
            .lock()
            .map(|tasks| tasks.iter().filter(|t| !t.is_finished()).count())
            .unwrap_or(0);
        (peers, self.shared.udp.session_count(), dialers)
    }

    fn refresh_discovery_advertisement(&self) {
        let (space_tag_hex, join_tag, is_owner) = {
            let m = self.shared.membership.read().expect("membership lock");
            (m.space_tag_hex(), advertised_join_tag(&m), m.is_owner)
        };
        if let Ok(guard) = self.discovery.lock() {
            if let Some(ref disc) = *guard {
                let host = self.shared.local_host_snapshot();
                let _ = disc.update_advertisement(
                    &host,
                    self.local_addr.port(),
                    &space_tag_hex,
                    join_tag.as_deref(),
                    is_owner,
                );
            }
        }
    }

    /// Immediately evict `peer_id`, optionally flushing one final message before closing TCP.
    pub fn evict_peer(&self, peer_id: HostId, final_msg: Option<Message>) {
        if let Some(lan) = &self.shared.dial_lan { lan.forget(peer_id); }
        let removed = {
            let mut peers = self.shared.peers.write().expect("peers lock");
            peers.remove(&peer_id)
        };
        if let Some(peer) = removed {
            peer.evict_with_final_message(
                &self.shared.udp,
                self.shared.input_handler.as_ref(),
                final_msg,
            );
            if !self.shared.is_shutdown() {
                self.shared.send_lifecycle_event(NetEvent::PeerDisconnected {
                    host_id: peer_id,
                    conn_id: peer.conn_id,
                    timed_out: false,
                    reason: "removed from space".to_string(),
                });
            }
        }
    }

    /// Attempt an immediate manual peer connection to `addr` and wait until authenticated and
    /// installed (or deduplicated). On success, also registers `addr` for automatic reconnects.
    pub async fn connect_manual_wait(&self, addr: SocketAddr) -> Result<HostId, NetError> {
        if self.shared.is_shutdown() {
            return Err(NetError::HandshakeFailed("node is shutting down".into()));
        }
        let _manual = match &self.shared.dial_lan {
            Some(lan) => Some(lan.manual().await),
            None => None,
        };
        let stream = timeout(HANDSHAKE_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| NetError::HandshakeFailed(format!("connect to {addr} timed out")))??;

        let outcome = handle_outbound_connection(Arc::clone(&self.shared), stream, addr, None).await?;
        match outcome {
            ConnectOutcome::Installed(pid) | ConnectOutcome::Deduplicated(pid) => {
                // Pass `Some(pid)` so the reconnect loop immediately sees the already-live link
                // and sleeps instead of dialing a duplicate connection right after connect_manual_wait.
                self.spawn_manual_dialer(addr, Some(pid));
                Ok(pid)
            }
            ConnectOutcome::Shutdown
            | ConnectOutcome::JoinAdmitted
            | ConnectOutcome::JoinRejected => {
                Err(NetError::HandshakeFailed("node is shutting down".into()))
            }
        }
    }

    /// Update the local [`HostInfo`] advertised to future connecting peers during `Hello`.
    pub fn update_local_host(&self, host: HostInfo) {
        if let Ok(mut guard) = self.shared.local_host.write() {
            *guard = host;
        }
    }

    /// Manually dial a peer at `addr` (and reconnect with exponential backoff if it drops).
    pub fn connect_manual(&self, addr: SocketAddr) {
        self.spawn_manual_dialer(addr, None);
    }

    fn spawn_manual_dialer(&self, addr: SocketAddr, initial_peer_id: Option<HostId>) {
        if self.shared.is_shutdown() {
            return;
        }
        let wake = {
            let mut map = self
                .shared
                .active_manual_dialers
                .lock()
                .expect("active_manual_dialers lock");
            if let Some(existing) = map.get(&addr) {
                existing.notify_one();
                return;
            }
            let notify = Arc::new(Notify::new());
            map.insert(addr, Arc::clone(&notify));
            notify
        };

        let st = Arc::clone(&self.shared);
        let handle = self.shared.rt_handle.spawn(async move {
            manual_dial_loop(st, addr, wake, initial_peer_id).await;
        });
        if let Ok(mut tasks) = self.shared.dialer_tasks.lock() {
            tasks.push(handle);
        }
    }

    /// Send reliable TCP `msg` to connected peer `to` via its lock-free priority channel.
    /// Returns `true` if queued, `false` if `to` is not currently connected.
    #[inline]
    pub fn send(&self, to: HostId, msg: Message) -> bool {
        let sender = {
            let guard = self.shared.peers.read().expect("peers lock");
            guard.get(&to).map(|p| p.sender.clone())
        };
        match sender {
            Some(s) => s.send(msg).is_ok(),
            None => false,
        }
    }

    /// Send a coalesced cumulative [`Motion`] sample to connected peer `to` (UDP fast path or TCP
    /// fallback). Returns `true` if queued.
    #[inline]
    pub fn send_motion(&self, to: HostId, motion: Motion) -> bool {
        let sender = {
            let guard = self.shared.peers.read().expect("peers lock");
            guard.get(&to).map(|p| p.sender.clone())
        };
        match sender {
            Some(s) => s.send_motion(motion).is_ok(),
            None => false,
        }
    }

    /// Broadcast reliable TCP `msg` to all currently connected peers.
    pub fn broadcast(&self, msg: &Message) {
        let senders: Vec<PeerHandle> = {
            let guard = self.shared.peers.read().expect("peers lock");
            guard.values().map(|p| p.sender.clone()).collect()
        };
        for s in senders {
            let _ = s.send(msg.clone());
        }
    }

    /// Broadcast reliable TCP `msg` to all connected peers except `except`.
    pub fn broadcast_except(&self, except: Option<HostId>, msg: &Message) {
        let senders: Vec<PeerHandle> = {
            let guard = self.shared.peers.read().expect("peers lock");
            guard
                .values()
                .filter(|p| Some(p.host.id) != except)
                .map(|p| p.sender.clone())
                .collect()
        };
        for s in senders {
            let _ = s.send(msg.clone());
        }
    }

    /// Fetch the hot-path [`PeerHandle`] for a connected peer.
    pub fn peer_sender(&self, peer_id: HostId) -> Option<PeerHandle> {
        let guard = self.shared.peers.read().expect("peers lock");
        guard.get(&peer_id).map(|p| p.sender.clone())
    }

    /// Read the latest EWMA latency in milliseconds for `peer_id`.
    pub fn peer_latency_ms(&self, peer_id: HostId) -> Option<f64> {
        let guard = self.shared.peers.read().expect("peers lock");
        guard.get(&peer_id).and_then(|p| p.sender.latency_ms())
    }

    /// Return live diagnostics (UDP status, RTT percentiles, Motion jitter & gaps) for one peer.
    pub fn peer_diagnostics(&self, peer_id: HostId) -> Option<PeerNetDiagnostics> {
        let guard = self.shared.peers.read().expect("peers lock");
        let p = guard.get(&peer_id)?;
        let rtt = p
            .rtt_recorder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .summary();
        let motion = p.udp_rx.motion_stats();
        let udp_active = p.udp_tx.is_udp_active();
        let udp_fallback = p.udp_tx.is_fallback_active();
        let loss_pct = p.udp_rx.loss_pct();
        let jitter_ms = p
            .rtt_jitter
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .jitter_ms();
        Some(PeerNetDiagnostics {
            host_id: peer_id,
            udp_active,
            udp_fallback,
            rtt,
            motion,
            loss_pct,
            jitter_ms,
        })
    }

    /// Return live diagnostics for all currently connected peers.
    pub fn all_peer_diagnostics(&self) -> Vec<PeerNetDiagnostics> {
        let guard = self.shared.peers.read().expect("peers lock");
        guard
            .values()
            .map(|p| PeerNetDiagnostics {
                host_id: p.host.id,
                udp_active: p.udp_tx.is_udp_active(),
                udp_fallback: p.udp_tx.is_fallback_active(),
                rtt: p
                    .rtt_recorder
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .summary(),
                motion: p.udp_rx.motion_stats(),
                loss_pct: p.udp_rx.loss_pct(),
                jitter_ms: p
                    .rtt_jitter
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .jitter_ms(),
            })
            .collect()
    }

    /// Drain the numeric link telemetry gathered since the previous call: process-wide UDP loop
    /// health plus one snapshot per connected peer, ordered by connection ID. Meant to be called
    /// once a second by a single consumer, off the network threads.
    pub fn take_link_telemetry(&self) -> LinkTelemetry {
        let loops = self.shared.udp.take_loop_telemetry();
        let unassigned = self.shared.udp.take_unassigned();
        let guard = self
            .shared
            .peers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut peers: Vec<PeerLinkTelemetrySnapshot> = guard
            .values()
            .map(|p| {
                let (transport, gauges) = p.metrics.gauges.take_with_transport(Instant::now());
                let (rtt_samples, rtt_min_us, rtt_sum_us, rtt_max_us) = p.metrics.take_rtt_window();
                let (udp_tx_pkts, _) = p.udp_tx.tx_counters();
                let (udp_rx_pkts, rx_udp_bytes_total) = p.udp_rx.rx_counters();
                let (tx_input_bytes_total, tx_audio_bytes_total) = p.udp_tx.tx_channel_bytes();
                let (tcp_tx_pkts, tcp_rx_pkts, tx_ctrl_bytes_total) = p.metrics.tcp_counters();
                let peaks = p.metrics.take_peaks();
                PeerLinkTelemetrySnapshot {
                    host_id: p.host.id,
                    conn_id: p.conn_id,
                    endpoints: crate::path::Endpoints::new(
                        p.local_endpoint, p.remote_ip, p.connected_at, tx_input_bytes_total > 0,
                    ),
                    gauges: crate::gauges::Sample { udp_unassigned_n: unassigned, ..gauges },
                    transport,
                    rtt_samples,
                    rtt_min_us,
                    rtt_sum_us,
                    rtt_max_us,
                    tx_packets_total: udp_tx_pkts.saturating_add(tcp_tx_pkts),
                    rx_packets_total: udp_rx_pkts.saturating_add(tcp_rx_pkts),
                    udp_lost_packets_total: p.udp_rx.udp_lost_packets(),
                    tx_drops_total: p.metrics.tx_drops_total(),
                    motion_gap_max_us: peaks.motion_gap_max_us,
                    keepalive_samples: peaks.keepalive_samples,
                    keepalive_offset_min_us: peaks.keepalive_offset_min_us,
                    keepalive_offset_max_us: peaks.keepalive_offset_max_us,
                    net_wake_late_max_us: peaks.net_wake_late_max_us,
                    udp_queue_max_us: peaks.udp_queue_max_us,
                    tcp_queue_max_us: peaks.tcp_queue_max_us,
                    tcp_write_max_us: peaks.tcp_write_max_us,
                    tx_input_bytes_total,
                    tx_audio_bytes_total,
                    tx_ctrl_bytes_total,
                    rx_udp_bytes_total,
                    rx_audio_bytes_total: p.udp_rx.rx_audio_bytes(),
                    delay_samples: p.metrics.take_delay_samples(),
                }
            })
            .collect();
        drop(guard);
        peers.sort_unstable_by_key(|p| p.conn_id);
        LinkTelemetry { peers, ..loops }
    }

    /// Snapshot of currently connected peers' [`HostInfo`].
    pub fn connected_peers(&self) -> Vec<HostInfo> {
        let guard = self.shared.peers.read().expect("peers lock");
        guard.values().map(|p| p.host.clone()).collect()
    }

    /// Run an active encrypted UDP latency & jitter benchmark against connected `peer_id`
    /// without grabbing or moving the cursor on either machine.
    pub async fn bench_peer(
        &self,
        peer_id: HostId,
        duration: Duration,
        interval: Duration,
    ) -> Result<BenchReport, NetError> {
        let (peer_name, udp_tx, udp_rx, rtt_recorder) = {
            let guard = self.shared.peers.read().expect("peers lock");
            let p = guard.get(&peer_id).ok_or(NetError::NotConnected(peer_id))?;
            (
                p.host.name.clone(),
                Arc::clone(&p.udp_tx),
                Arc::clone(&p.udp_rx),
                Arc::clone(&p.rtt_recorder),
            )
        };

        let (bench_tx, bench_rx) = flume::bounded::<BenchPongSample>(2048);
        udp_rx.set_bench_sink(Some(bench_tx));

        struct SinkGuard(Arc<UdpPeerRx>);
        impl Drop for SinkGuard {
            fn drop(&mut self) {
                self.0.set_bench_sink(None);
            }
        }
        let shared_shutdown = Arc::clone(&self.shared);
        let interval = interval.max(Duration::from_millis(1));

        // Run the benchmark pacer on a dedicated high-priority OS thread with 1 ms Windows timer
        // resolution so 250 Hz (4 ms) probes are not quantized by default 15.6 ms timers or
        // Tokio scheduler jitter.
        let report = tokio::task::spawn_blocking(move || {
            crate::priority::set_current_thread_high_priority();
            let _timer_guard = crate::priority::ScopedTimerResolution::acquire_1ms();
            let _sink_guard = SinkGuard(Arc::clone(&udp_rx));

            let bench_start = Instant::now();
            let (tx_pkts_start, tx_bytes_start) = udp_tx.tx_counters();
            let (rx_pkts_start, rx_bytes_start) = udp_rx.rx_counters();
            let end_at = bench_start + duration;
            let mut next_tick = bench_start;
            let mut sent = 0u64;
            let mut seen_seqs: HashSet<u64> = HashSet::new();
            let mut rtt_samples = Vec::new();
            let mut jitter_samples = Vec::new();
            let mut last_rx: Option<Instant> = None;
            let mut last_dt_us: Option<u64> = None;
            let mut gaps_over_8ms = 0u64;
            let mut gaps_over_16ms = 0u64;

            while Instant::now() < end_at {
                if shared_shutdown.is_shutdown() {
                    break;
                }
                let now = Instant::now();
                if now < next_tick {
                    // Use `std::thread::sleep` (high-resolution waitable timer on Windows) rather
                    // than `flume::recv_timeout` (`park_timeout` / `WaitOnAddress`), which Windows
                    // 11 can quantize to 15.6 ms in background processes. Pong timestamps are
                    // recorded on the UDP RX thread (`sample.rx_at`), so draining on wake preserves
                    // exact RTT and inter-arrival jitter measurements.
                    std::thread::sleep(next_tick - now);
                    while let Ok(sample) = bench_rx.try_recv() {
                        record_bench_sample(
                            bench_start,
                            sample,
                            sent,
                            &mut seen_seqs,
                            &mut rtt_samples,
                            &mut jitter_samples,
                            &mut last_rx,
                            &mut last_dt_us,
                            &mut gaps_over_8ms,
                            &mut gaps_over_16ms,
                            &udp_rx,
                        );
                    }
                    continue;
                }

                sent += 1;
                let sent_us = bench_start.elapsed().as_micros() as u64;
                udp_tx.enqueue_control(UdpPacket::BenchPing { seq: sent, sent_us });
                next_tick += interval;
                if next_tick < now {
                    next_tick = now + interval;
                }

                while let Ok(sample) = bench_rx.try_recv() {
                    record_bench_sample(
                        bench_start,
                        sample,
                        sent,
                        &mut seen_seqs,
                        &mut rtt_samples,
                        &mut jitter_samples,
                        &mut last_rx,
                        &mut last_dt_us,
                        &mut gaps_over_8ms,
                        &mut gaps_over_16ms,
                        &udp_rx,
                    );
                }
            }

            // Briefly drain in-flight pongs (up to 100 ms).
            let drain_deadline = Instant::now() + Duration::from_millis(100);
            while (rtt_samples.len() as u64) < sent {
                let Some(rem) = drain_deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                match bench_rx.recv_timeout(rem) {
                    Ok(sample) => {
                        record_bench_sample(
                            bench_start,
                            sample,
                            sent,
                            &mut seen_seqs,
                            &mut rtt_samples,
                            &mut jitter_samples,
                            &mut last_rx,
                            &mut last_dt_us,
                            &mut gaps_over_8ms,
                            &mut gaps_over_16ms,
                            &udp_rx,
                        );
                    }
                    Err(_) => break,
                }
            }

            let received = rtt_samples.len() as u64;
            let loss_pct = if sent > 0 {
                ((sent.saturating_sub(received)) as f64 / sent as f64) * 100.0
            } else {
                0.0
            };

            let (transport, rtt) = if received > 0 {
                ("udp".to_string(), LatencySummary::from_samples(&rtt_samples))
            } else {
                (
                    "tcp-fallback".to_string(),
                    rtt_recorder
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .summary(),
                )
            };

            let elapsed = bench_start.elapsed();
            let elapsed_secs = elapsed.as_secs_f64().max(1e-6);
            let (tx_pkts_end, tx_bytes_end) = udp_tx.tx_counters();
            let (rx_pkts_end, rx_bytes_end) = udp_rx.rx_counters();

            BenchReport {
                peer_id,
                peer_name,
                transport,
                duration_ms: elapsed.as_millis() as u64,
                sent,
                received,
                loss_pct,
                rtt,
                inter_arrival_jitter: LatencySummary::from_samples(&jitter_samples),
                gaps_over_8ms,
                gaps_over_16ms,
                tx_packets_per_sec: tx_pkts_end.saturating_sub(tx_pkts_start) as f64 / elapsed_secs,
                tx_bytes_per_sec: tx_bytes_end.saturating_sub(tx_bytes_start) as f64 / elapsed_secs,
                rx_packets_per_sec: rx_pkts_end.saturating_sub(rx_pkts_start) as f64 / elapsed_secs,
                rx_bytes_per_sec: rx_bytes_end.saturating_sub(rx_bytes_start) as f64 / elapsed_secs,
            }
        })
        .await
        .map_err(|e| NetError::Io(std::io::Error::other(e.to_string())))?;

        Ok(report)
    }

    /// Stop listening, unregister mDNS, cancel all dialers, stop UDP threads, and drop all peers.
    pub fn shutdown(&self) {
        if self.shared.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        self.shared.shutdown_notify.notify_waiters();

        if let Some(t) = self.accept_task.lock().expect("accept_task").take() {
            t.abort();
        }
        if let Some(t) = self.discovery_task.lock().expect("discovery_task").take() {
            t.abort();
        }
        if let Some(d) = self.discovery.lock().expect("discovery").take() {
            d.shutdown();
        }
        if let Ok(mut tasks) = self.shared.dialer_tasks.lock() {
            for t in tasks.drain(..) {
                t.abort();
            }
        }
        if let Ok(mut peers) = self.shared.peers.write() {
            for (_, peer) in peers.drain() {
                peer.abort(&self.shared.udp);
            }
        }
        self.shared.udp.shutdown();
    }
}

impl Drop for NetNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn record_bench_sample(
    bench_start: Instant,
    sample: BenchPongSample,
    max_sent: u64,
    seen_seqs: &mut HashSet<u64>,
    rtt_samples: &mut Vec<u64>,
    jitter_samples: &mut Vec<u64>,
    last_rx: &mut Option<Instant>,
    last_dt_us: &mut Option<u64>,
    gaps_over_8ms: &mut u64,
    gaps_over_16ms: &mut u64,
    udp_rx: &UdpPeerRx,
) {
    // Reject unsolicited, out-of-range, or duplicate BenchPong sequence numbers so a malicious
    // peer cannot cause unbounded Vec allocation or skew benchmark metrics.
    if sample.seq == 0 || sample.seq > max_sent || !seen_seqs.insert(sample.seq) {
        return;
    }
    let rx_us = sample.rx_at.saturating_duration_since(bench_start).as_micros() as u64;
    let rtt_us = rx_us.saturating_sub(sample.sent_us);
    rtt_samples.push(rtt_us);
    udp_rx.record_rtt_us(rtt_us);

    if let Some(prev) = *last_rx {
        let dt_us = sample.rx_at.saturating_duration_since(prev).as_micros() as u64;
        if let Some(prev_dt) = *last_dt_us {
            jitter_samples.push(dt_us.abs_diff(prev_dt));
        }
        *last_dt_us = Some(dt_us);
        if dt_us > 16_000 {
            *gaps_over_16ms += 1;
            *gaps_over_8ms += 1;
        } else if dt_us > 8_000 {
            *gaps_over_8ms += 1;
        }
    }
    *last_rx = Some(sample.rx_at);
}

/// Merge mDNS-learned candidate addresses with existing candidates for a Space member:
/// - Always keeps `last_good` (last authenticated listening address) at index 0.
/// - Preserves earlier known candidates while reserving room for fresh mDNS candidates so
///   neither a spoofed burst nor a full stale table can crowd out legitimate addresses.
/// - Strictly deduplicates and caps the returned list at `cap`.
fn merge_peer_addrs(
    existing: &[SocketAddr],
    incoming: &[SocketAddr],
    last_good: Option<SocketAddr>,
    cap: usize,
) -> Vec<SocketAddr> {
    merge_peer_addrs_where(existing, incoming, last_good, cap, is_mdns_dialable_peer_addr)
}

fn merge_peer_addrs_where(
    existing: &[SocketAddr],
    incoming: &[SocketAddr],
    last_good: Option<SocketAddr>,
    cap: usize,
    dialable: fn(SocketAddr) -> bool,
) -> Vec<SocketAddr> {
    if cap == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(cap);
    if let Some(good) = last_good {
        out.push(good);
    }

    let mut incoming_sorted: Vec<SocketAddr> = incoming
        .iter()
        .copied()
        .filter(|a| dialable(*a) && !out.contains(a))
        .collect();
    sort_preferred_addrs(&mut incoming_sorted);

    let existing_clean: Vec<SocketAddr> = existing
        .iter()
        .copied()
        .filter(|a| !out.contains(a))
        .collect();

    let incoming_new: Vec<SocketAddr> = incoming_sorted
        .into_iter()
        .filter(|a| !existing_clean.contains(a))
        .collect();

    let remaining = cap.saturating_sub(out.len());
    if remaining == 0 {
        return out;
    }

    // Reserve at least half of the remaining slots for existing candidates and half for fresh
    // incoming candidates so a single spoofed burst cannot wipe existing candidates, while a
    // legitimate roam still gets admitted even if existing slots were full.
    let existing_budget = if existing_clean.len() + incoming_new.len() <= remaining {
        existing_clean.len()
    } else {
        existing_clean.len().min(remaining - (remaining / 2).min(incoming_new.len()))
    };
    out.extend(existing_clean.iter().copied().take(existing_budget));

    let incoming_budget = cap.saturating_sub(out.len());
    out.extend(incoming_new.iter().copied().take(incoming_budget));

    if out.len() < cap {
        for &a in existing_clean.iter().skip(existing_budget) {
            if out.len() >= cap {
                break;
            }
            out.push(a);
        }
    }
    out
}

fn apply_mdns_discovered_peer(
    disc_shared: &Arc<SharedState>,
    peer: crate::discovery::DiscoveredPeer,
) {
    apply_discovered_peer(disc_shared, peer, is_mdns_dialable_peer_addr);
}

/// `dialable` is the mDNS rule everywhere but in [`NetNode::inject_discovered_peer`].
fn apply_discovered_peer(
    disc_shared: &Arc<SharedState>,
    peer: crate::discovery::DiscoveredPeer,
    dialable: fn(SocketAddr) -> bool,
) {
    if peer.version != 0 && peer.version != PROTOCOL_VERSION {
        tracing::warn!(
            peer_id = %peer.host_id,
            remote_version = peer.version,
            local_version = PROTOCOL_VERSION,
            "ignoring mDNS peer with mismatched protocol version"
        );
        return;
    }
    // Security: only accept and dial peers present in our owner-signed
    // SpaceState::members (prevents unauthenticated LAN mDNS SSRF and
    // task/map exhaustion by spoofed host_ids advertising our space tag).
    if !disc_shared.is_authorized_member_id(peer.host_id) {
        tracing::debug!(
            peer_id = %peer.host_id,
            "ignoring mDNS peer not present in signed SpaceState members"
        );
        return;
    }
    // Reject loopback / non-dialable addresses learned from unauthenticated mDNS.
    let mut filtered: Vec<SocketAddr> = peer
        .addrs
        .into_iter()
        .filter(|a| dialable(*a))
        .collect();
    if filtered.is_empty() {
        return;
    }
    sort_preferred_addrs(&mut filtered);
    filtered.truncate(MAX_DISCOVERED_ADDRS_PER_PEER);

    let last_good = disc_shared
        .last_auth_addrs
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&peer.host_id)
        .copied();

    {
        let mut latest = disc_shared
            .latest_mdns_addrs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if latest.contains_key(&peer.host_id) || latest.len() < MAX_DISCOVERED_PEERS {
            latest.insert(peer.host_id, filtered.clone());
        }
    }

    {
        let mut map = disc_shared
            .discovered_addrs
            .lock()
            .expect("discovered_addrs lock");
        if map.contains_key(&peer.host_id) || map.len() < MAX_DISCOVERED_PEERS {
            let existing = map.get(&peer.host_id).map(Vec::as_slice).unwrap_or(&[]);
            let merged = merge_peer_addrs_where(
                existing,
                &filtered,
                last_good,
                MAX_DISCOVERED_ADDRS_PER_PEER,
                dialable,
            );
            map.insert(peer.host_id, merged);
        }
    }

    // Mesh rule: lower HostId dials, higher HostId accepts.
    if disc_shared.local_id < peer.host_id {
        ensure_peer_dialer_with_source(Arc::clone(disc_shared), peer.host_id, false);
    } else {
        tracing::debug!(
            peer_id = %peer.host_id,
            name = %peer.name,
            "discovered peer with lower HostId; waiting for inbound dial"
        );
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn ensure_peer_dialer(shared: Arc<SharedState>, peer_id: HostId) {
    ensure_peer_dialer_with_source(shared, peer_id, true);
}

fn ensure_peer_dialer_with_source(shared: Arc<SharedState>, peer_id: HostId, is_lifecycle: bool) {
    if !shared.is_authorized_member_id(peer_id) {
        return;
    }
    let wake = {
        let mut map = shared
            .active_peer_dialers
            .lock()
            .expect("active_peer_dialers lock");
        if let Some(existing) = map.get(&peer_id) {
            if is_lifecycle {
                existing.lifecycle.notify_one();
            } else {
                existing.mdns_hint.notify_one();
            }
            return;
        }
        let notify = Arc::new(PeerDialerWake {
            lifecycle: Notify::new(),
            mdns_hint: Notify::new(),
        });
        map.insert(peer_id, Arc::clone(&notify));
        notify
    };

    let st = Arc::clone(&shared);
    let handle = shared.rt_handle.spawn(async move {
        discovered_peer_dial_loop(st, peer_id, wake).await;
    });
    if let Ok(mut tasks) = shared.dialer_tasks.lock() {
        tasks.push(handle);
    }
}

/// Minimum interval between mDNS-triggered early wakes while a disconnected peer is in
/// long reconnect backoff (>= 1s). Keeps post-outage mDNS recovery fast without letting
/// unauthenticated mDNS floods bypass backoff.
const MDNS_HINT_WAKE_COOLDOWN: Duration = Duration::from_secs(2);

async fn discovered_peer_dial_loop(
    shared: Arc<SharedState>,
    peer_id: HostId,
    wake: Arc<PeerDialerWake>,
) {
    let mut backoff = RECONNECT_INITIAL_BACKOFF;
    let mut fast_retry_until = Instant::now();
    let mut last_mdns_wake = Instant::now()
        .checked_sub(MDNS_HINT_WAKE_COOLDOWN)
        .unwrap_or_else(Instant::now);

    loop {
        if shared.is_shutdown() {
            break;
        }
        // Stop dialing immediately if this peer was removed from the signed Space member list.
        if !shared.is_authorized_member_id(peer_id) {
            if let Ok(mut map) = shared.active_peer_dialers.lock() {
                map.remove(&peer_id);
            }
            if let Ok(mut addrs) = shared.discovered_addrs.lock() {
                addrs.remove(&peer_id);
            }
            if let Ok(mut latest) = shared.latest_mdns_addrs.lock() {
                latest.remove(&peer_id);
            }
            break;
        }

        let addrs = shared
            .discovered_addrs
            .lock()
            .expect("discovered_addrs lock")
            .get(&peer_id)
            .cloned()
            .unwrap_or_default();
        let latest_mdns = shared
            .latest_mdns_addrs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&peer_id)
            .cloned();

        // An address announcement is a hint. Keep forwarding on the old session until
        // a silent path is replaced by a handshake with this specific member's static key.
        let active = shared.peers.read().expect("peers lock").get(&peer_id).map(|p| {
            let silent = p.connected_at.elapsed().saturating_sub(Duration::from_millis(
                p.last_rx_ms.load(Ordering::Relaxed),
            ));
            (p.conn_id, p.remote_ip, p.remote_port, p.is_outbound, silent)
        });
        let is_same_active = |addr: SocketAddr| -> bool {
            match active {
                Some((_, ip, port, true, _)) => {
                    (IpBackoffTracker::normalize_ip(addr.ip()), addr.port()) == (ip, port)
                }
                Some((_, ip, _, false, _)) => IpBackoffTracker::normalize_ip(addr.ip()) == ip,
                None => false,
            }
        };
        if let Some((_, _, _, _, silent)) = active {
            // Only treat the path as changed when the latest mDNS announcement no longer includes
            // the active peer address (true roam). Multi-homed peers that advertise multiple
            // addresses alongside the active one must not trigger periodic probes.
            let observed = latest_mdns.as_deref().unwrap_or(&addrs);
            let changed = !observed.is_empty() && observed.iter().all(|&addr| !is_same_active(addr));
            let grace = crate::udp::PATH_PROBE_DELAY;
            if !changed || silent < grace {
                backoff = RECONNECT_INITIAL_BACKOFF;
                tokio::select! {
                    _ = shared.shutdown_notify.notified() => break,
                    _ = wake.lifecycle.notified() => {
                        fast_retry_until = Instant::now() + Duration::from_secs(4);
                    },
                    _ = wake.mdns_hint.notified() => {},
                    _ = tokio::time::sleep(grace.saturating_sub(silent)), if changed => {},
                }
                continue;
            }
        }
        if addrs.is_empty() {
            tokio::select! {
                _ = shared.shutdown_notify.notified() => break,
                _ = wake.lifecycle.notified() => continue,
                _ = wake.mdns_hint.notified() => continue,
            }
        }

        let mut connected_ok = false;
        // Set when a new address was announced while the old ones were being tried.
        let mut readdress = false;
        // The addresses in the order of preference, without the one of the link that is up.
        let mut candidates: Vec<SocketAddr> = addrs
            .iter()
            .copied()
            .filter(|&addr| !(active.is_some() && is_same_active(addr)))
            .collect();
        while !candidates.is_empty() {
            if shared.is_shutdown() || !shared.is_authorized_member_id(peer_id) {
                return;
            }
            if shared.peers.read().expect("peers lock").get(&peer_id)
                .is_some_and(|p| active.is_none_or(|(id, _, _, _, _)| id != p.conn_id))
            {
                connected_ok = true;
                backoff = RECONNECT_INITIAL_BACKOFF;
                break;
            }
            // An announcement that brings an address not yet among these does not wait for
            // the attempts in flight, which may be at an address the peer has left. It is a
            // hint from the network and not from the peer, so it is listened to as rarely as
            // the one that wakes a waiting dialler.
            let first = {
                let attempt = lan::connect(&shared, peer_id, &candidates, active.is_some());
                tokio::pin!(attempt);
                loop {
                    let hint_allowed = shared.dial_stagger.is_some()
                        && last_mdns_wake.elapsed() >= MDNS_HINT_WAKE_COOLDOWN;
                    tokio::select! {
                        first = &mut attempt => break Some(first),
                        _ = wake.mdns_hint.notified(), if hint_allowed => {
                            let known = shared
                                .discovered_addrs
                                .lock()
                                .expect("discovered_addrs lock")
                                .get(&peer_id)
                                .cloned()
                                .unwrap_or_default();
                            if known.iter().any(|addr| !addrs.contains(addr)) {
                                last_mdns_wake = Instant::now();
                                break None;
                            }
                        }
                    }
                }
            };
            let Some(first) = first else {
                readdress = true;
                break;
            };
            let Some((addr, stream)) = first else {
                tracing::debug!(%peer_id, tried = candidates.len(), "no address answered");
                break;
            };
            candidates.retain(|&tried| tried != addr);
            match handle_outbound_connection(Arc::clone(&shared), stream, addr, Some(peer_id)).await {
                Ok(ConnectOutcome::Deduplicated(_)) if active.is_some() => break,
                Ok(ConnectOutcome::Installed(_) | ConnectOutcome::Deduplicated(_)) => {
                    connected_ok = true;
                    backoff = RECONNECT_INITIAL_BACKOFF;
                    break;
                }
                Ok(
                    ConnectOutcome::Shutdown
                    | ConnectOutcome::JoinAdmitted
                    | ConnectOutcome::JoinRejected,
                ) => return,
                Err(err) => {
                    if let Some(lan) = &shared.dial_lan {
                        lan.handshake_failed(peer_id, addr);
                    }
                    tracing::warn!(%peer_id, %addr, error = %err, "outbound peer handshake failed");
                    shared.send_best_effort_event(NetEvent::dial_error(addr, err));
                }
            }
        }

        if connected_ok {
            last_mdns_wake = Instant::now()
                .checked_sub(MDNS_HINT_WAKE_COOLDOWN)
                .unwrap_or_else(Instant::now);
            continue;
        }
        if readdress {
            continue;
        }

        // Local lifecycle events (disconnect / eviction) wake immediately and reset backoff.
        // Unauthenticated mDNS hints never reset backoff, but once backoff has grown to >= 1s
        // a rate-limited mDNS hint can still wake the dialer promptly when a peer returns.
        let allow_mdns_wake =
            backoff >= Duration::from_secs(1) && last_mdns_wake.elapsed() >= MDNS_HINT_WAKE_COOLDOWN;
        tokio::select! {
            _ = shared.shutdown_notify.notified() => break,
            _ = wake.lifecycle.notified() => {
                backoff = RECONNECT_INITIAL_BACKOFF;
                fast_retry_until = Instant::now() + Duration::from_secs(4);
            },
            _ = wake.mdns_hint.notified(), if allow_mdns_wake => {
                last_mdns_wake = Instant::now();
            },
            _ = tokio::time::sleep(backoff) => {
                backoff = next_reconnect_backoff(backoff, fast_retry_until);
            },
        }
    }
}

/// Set to restore the rule before 0.8.6: a manual dialler dials its address even when
/// discovery's dialler for the same peer has that address too, and after a drop the peer is
/// connected twice.
pub const DIAL_TWICE_ENV: &str = "SEAM_DIAL_TWICE";

/// Environment switch for the head start each address gets over the next one when a peer is
/// dialled, in milliseconds. `0` restores the rule before it existed: one address at a time,
/// each given the whole connect timeout before the next is tried.
pub const DIAL_STAGGER_ENV: &str = "SEAM_DIAL_STAGGER_MS";

/// Long enough for any computer on a local network to answer, so the preferred address still
/// wins when it works, and short next to the 1.2 s that an address nobody answers at costs.
const DEFAULT_DIAL_STAGGER: Duration = Duration::from_millis(150);

fn dial_stagger(env: Option<&str>) -> Option<Duration> {
    match env.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(ms) => Some(Duration::from_millis(ms)),
        None => Some(DEFAULT_DIAL_STAGGER),
    }
}

/// Connect to the first of `addrs` that answers. Each address is tried `stagger` after the one
/// before it, or as soon as that one has failed, and every attempt keeps its whole connect
/// timeout; with no stagger they are tried one after another. Who answered is not yet known to
/// be the peer: the caller's handshake decides that, and on failure calls again without it.
async fn connect_first(
    addrs: &[SocketAddr],
    stagger: Option<Duration>,
) -> Option<(SocketAddr, TcpStream)> {
    let mut attempts = tokio::task::JoinSet::new();
    let mut next = 0;
    loop {
        let may_start = next < addrs.len() && (stagger.is_some() || attempts.is_empty());
        if may_start {
            let addr = addrs[next];
            next += 1;
            attempts.spawn(async move {
                match timeout(DIAL_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                    Ok(Ok(stream)) => Some((addr, stream)),
                    Ok(Err(err)) => {
                        tracing::debug!(%addr, error = %err, "outbound TCP connect failed");
                        None
                    }
                    Err(_) => {
                        tracing::debug!(%addr, "outbound TCP connect timed out");
                        None
                    }
                }
            });
        }
        if attempts.is_empty() {
            return None;
        }
        tokio::select! {
            done = attempts.join_next() => {
                if let Some(Ok(Some(connected))) = done {
                    return Some(connected);
                }
            }
            _ = tokio::time::sleep(stagger.unwrap_or_default()), if stagger.is_some() && next < addrs.len() => {}
        }
    }
}

fn next_reconnect_backoff(previous: Duration, fast_retry_until: Instant) -> Duration {
    let cap = if Instant::now() < fast_retry_until {
        Duration::from_millis(250)
    } else {
        RECONNECT_MAX_BACKOFF
    };
    (previous * 2).min(cap)
}

async fn manual_dial_loop(
    shared: Arc<SharedState>,
    addr: SocketAddr,
    wake: Arc<Notify>,
    initial_peer_id: Option<HostId>,
) {
    let mut backoff = RECONNECT_INITIAL_BACKOFF;
    let mut fast_retry_until = Instant::now();
    let mut known_peer_id: Option<HostId> = initial_peer_id;

    loop {
        if shared.is_shutdown() {
            break;
        }

        if let Some(pid) = known_peer_id {
            if !shared.is_authorized_member_id(pid) {
                if let Ok(mut map) = shared.active_manual_dialers.lock() {
                    map.remove(&addr);
                }
                break;
            }
            let is_connected = shared.peers.read().expect("peers lock").contains_key(&pid);
            if is_connected {
                backoff = RECONNECT_INITIAL_BACKOFF;
                tokio::select! {
                    _ = shared.shutdown_notify.notified() => break,
                    _ = wake.notified() => {
                        fast_retry_until = Instant::now() + Duration::from_secs(4);
                        continue;
                    },
                }
            }
            // Discovery's dialler has this address among its own: one connection is enough.
            // Looked at again from time to time, in case that dialler goes away.
            if shared.discovery_dials(pid, addr) {
                tokio::select! {
                    _ = shared.shutdown_notify.notified() => break,
                    _ = wake.notified() => {},
                    _ = tokio::time::sleep(RECONNECT_MAX_BACKOFF) => {},
                }
                continue;
            }
        }

        let manual = match &shared.dial_lan {
            Some(lan) => Some(lan.manual().await),
            None => None,
        };
        match timeout(DIAL_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(stream)) => {
                match handle_outbound_connection(Arc::clone(&shared), stream, addr, known_peer_id).await {
                    Ok(ConnectOutcome::Installed(pid) | ConnectOutcome::Deduplicated(pid)) => {
                        known_peer_id = Some(pid);
                        backoff = RECONNECT_INITIAL_BACKOFF;
                        continue;
                    }
                    Ok(
                        ConnectOutcome::Shutdown
                        | ConnectOutcome::JoinAdmitted
                        | ConnectOutcome::JoinRejected,
                    ) => break,
                    Err(err) => {
                        tracing::warn!(%addr, error = %err, "manual dial handshake failed");
                        shared.send_best_effort_event(NetEvent::dial_error(addr, err));
                    }
                }
            }
            Ok(Err(err)) => {
                tracing::debug!(%addr, error = %err, "manual TCP connect failed");
                shared.send_best_effort_event(NetEvent::DialError {
                    addr,
                    host_id: None,
                    error: format!("connect to {addr} failed: {err}"),
                    unreachable: true,
                });
            }
            Err(_) => {
                tracing::debug!(%addr, "manual TCP connect timed out");
                shared.send_best_effort_event(NetEvent::DialError {
                    addr,
                    host_id: None,
                    error: format!("connect to {addr} timed out"),
                    unreachable: true,
                });
            }
        }

        drop(manual);
        tokio::select! {
            _ = shared.shutdown_notify.notified() => break,
            _ = wake.notified() => {
                backoff = RECONNECT_INITIAL_BACKOFF;
            },
            _ = tokio::time::sleep(backoff) => {
                backoff = next_reconnect_backoff(backoff, fast_retry_until);
            },
        }
    }
}

enum ConnectOutcome {
    /// Installed as the active connection for `HostId`.
    Installed(HostId),
    /// Deduplicated in favor of an already-live connection for `HostId`.
    Deduplicated(HostId),
    /// Inbound Mode-Join request admitted a new member cleanly.
    JoinAdmitted,
    /// Inbound Mode-Join request was rejected (`JoinsClosed`, `NotOwner`, or `Rejected`).
    JoinRejected,
    /// Node is shutting down.
    Shutdown,
}

/// Adopt a peer-provided `SpaceState` iff its `space_id` and `owner_signing_pub` match our
/// pinned values, its Ed25519 signature verifies strictly, and its `version` is strictly newer.
///
/// Returns `Ok(true)` if adopted and local host is STILL a member, `Err(())` if adopted and
/// local host was REMOVED (having already emitted `NetEvent::RemovedFromSpace`), or `Ok(false)`
/// if rejected/stale.
fn try_adopt_space_state(shared: &Arc<SharedState>, incoming: SpaceState) -> Result<bool, ()> {
    let (accepted, still_member) = {
        let mut m = shared.membership.write().expect("membership lock");
        let pinned_space_id = m.space_state.space_id;
        let pinned_owner_pub = m.space_state.owner_signing_pub;
        if incoming.version <= m.space_state.version {
            return Ok(false);
        }
        if !verify_space_state(&incoming, pinned_space_id, &pinned_owner_pub) {
            tracing::warn!(
                incoming_version = incoming.version,
                "rejecting SpaceState with invalid owner signature or tampered payload"
            );
            return Ok(false);
        }
        m.space_state = incoming.clone();
        let still = space_state_has_member(
            &m.space_state,
            shared.local_id,
            shared.identity.noise_public(),
        );
        (true, still)
    };

    if !accepted {
        return Ok(false);
    }
    if !still_member {
        shared.send_lifecycle_event(NetEvent::RemovedFromSpace(incoming));
        return Err(());
    }

    evict_unauthorized_peers(shared, &incoming);
    shared.send_lifecycle_event(NetEvent::SpaceStateUpdated(incoming));
    Ok(true)
}

/// Immediately evict any currently connected peers whose `(host_id, static_pub)` is no longer in
/// `state.members`, flushing `Message::MemberRejected` before closing TCP, and prune removed
/// members from mDNS discovery / dialer tables.
fn evict_unauthorized_peers(shared: &Arc<SharedState>, state: &SpaceState) {
    let member_ids: HashSet<HostId> = state.members.iter().map(|m| m.host_id).collect();
    if let Ok(mut addrs) = shared.discovered_addrs.lock() {
        addrs.retain(|id, _| member_ids.contains(id));
    }
    if let Some(lan) = &shared.dial_lan { lan.retain(&member_ids); }
    if let Ok(mut auth_addrs) = shared.last_auth_addrs.lock() {
        auth_addrs.retain(|id, _| member_ids.contains(id));
    }
    // Wake dialers for any removed members so their loops exit immediately.
    if let Ok(dialers) = shared.active_peer_dialers.lock() {
        for (id, wake) in dialers.iter() {
            if !member_ids.contains(id) {
                wake.lifecycle.notify_one();
            }
        }
    }

    let to_evict: Vec<(HostId, ActivePeer)> = {
        let mut peers = shared.peers.write().expect("peers lock");
        let bad_ids: Vec<HostId> = peers
            .iter()
            .filter_map(|(&id, p)| {
                if !space_state_has_member(state, id, &p.static_pub) {
                    Some(id)
                } else {
                    None
                }
            })
            .collect();
        bad_ids
            .into_iter()
            .filter_map(|id| peers.remove(&id).map(|p| (id, p)))
            .collect()
    };

    for (peer_id, peer) in to_evict {
        tracing::info!(%peer_id, "evicting peer removed from SpaceState");
        peer.evict_with_final_message(
            &shared.udp,
            shared.input_handler.as_ref(),
            Some(Message::MemberRejected {
                reason: MemberRejectReason::Removed,
                space_state: Some(state.clone()),
            }),
        );
        if !shared.is_shutdown() {
            shared.send_lifecycle_event(NetEvent::PeerDisconnected {
                host_id: peer_id,
                conn_id: peer.conn_id,
                timed_out: false,
                reason: "removed from space".to_string(),
            });
        }
    }
}

/// Handle an inbound TCP connection: dispatch Mode-Member (`0x01`) vs Mode-Join (`0x02`) via
/// Noise `XXpsk3`, holding both the global and per-IP handshake permits until full authentication
/// and membership/join verification completes.
async fn handle_inbound_connection(
    shared: Arc<SharedState>,
    stream: TcpStream,
    addr: SocketAddr,
    inbound_permit: OwnedSemaphorePermit,
    ip_guard: InboundIpGuard,
) -> Result<ConnectOutcome, (NetError, bool)> {
    let (member_psk, join_psk, is_owner) = {
        let m = shared.membership.read().expect("membership lock");
        (m.member_psk, m.join_psk, m.is_owner)
    };

    let mut is_join_mode = false;
    let mut skip_failure_record = false;
    let hs = match timeout(
        HANDSHAKE_TIMEOUT,
        noise_handshake_responder(stream, shared.identity.noise_private(), |mode| match mode {
            CONN_MODE_MEMBER => Ok(member_psk),
            CONN_MODE_JOIN => {
                is_join_mode = true;
                if !is_owner {
                    skip_failure_record = true;
                    return Err(NetError::PeerRejected(
                        "non-owner does not accept join connections".into(),
                    ));
                }
                // The attempt is counted against the per-address, per-/64 and global limits
                // here, before any PAKE byte, and taken back only by an admission. Counting it
                // when it ends would let every connection already in flight make a guess before
                // the first failure is recorded (SEAM-08-23).
                let admitted = shared
                    .ip_backoff
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .begin_join(addr.ip(), Instant::now());
                match admitted {
                    Ok(Some(backoff)) => tracing::warn!(
                        %addr,
                        backoff_ms = backoff.as_millis(),
                        "join backoff engaged after repeated join attempts"
                    ),
                    Ok(None) => {}
                    Err(wait) => {
                        tracing::debug!(
                            %addr,
                            wait_ms = wait.as_millis(),
                            "dropping inbound join connection: join backoff active"
                        );
                        skip_failure_record = true;
                        return Err(NetError::PeerRejected("join backoff active".into()));
                    }
                }
                join_psk.ok_or_else(|| {
                    NetError::WrongSpaceCode("join credentials unavailable on this node".into())
                })
            }
            other => Err(NetError::HandshakeFailed(format!(
                "unknown connection mode 0x{other:02x}"
            ))),
        }),
    )
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(_)) if skip_failure_record => {
            return Ok(ConnectOutcome::JoinRejected);
        }
        Ok(Err(err)) => return Err((err, is_join_mode)),
        Err(_) => {
            return Err((
                NetError::HandshakeFailed(format!(
                    "handshake timed out after {}s",
                    HANDSHAKE_TIMEOUT.as_secs()
                )),
                is_join_mode,
            ));
        }
    };

    match hs.mode {
        CONN_MODE_JOIN => {
            let res = handle_inbound_join(shared, hs, addr).await;
            drop((inbound_permit, ip_guard));
            res.map_err(|e| (e, true))
        }
        CONN_MODE_MEMBER => {
            complete_member_connection(shared, hs, addr, false, None, Some((inbound_permit, ip_guard)))
                .await
                .map_err(|e| (e, false))
        }
        other => Err((
            NetError::HandshakeFailed(format!("unexpected handshake mode 0x{other:02x}")),
            is_join_mode,
        )),
    }
}

/// Handle a Mode-Join (`0x02`) connection after Noise `XXpsk3(join_psk)` authentication succeeded.
async fn handle_inbound_join(
    shared: Arc<SharedState>,
    mut hs: HandshakeResult,
    addr: SocketAddr,
) -> Result<ConnectOutcome, NetError> {
    let req = match timeout(HANDSHAKE_TIMEOUT, hs.reader.read_message()).await {
        Ok(Ok(msg)) => msg,
        Ok(Err(err)) => {
            hs.writer.shutdown().await;
            return Err(err);
        }
        Err(_) => {
            hs.writer.shutdown().await;
            return Err(NetError::HandshakeFailed("timed out reading JoinRequest".into()));
        }
    };

    let (version, host) = match req {
        Message::JoinRequest { version, host } => (version, host),
        other => {
            hs.writer.shutdown().await;
            return Err(NetError::PeerRejected(format!(
                "expected JoinRequest in join mode, got {other:?}"
            )));
        }
    };

    if version != PROTOCOL_VERSION {
        let _ = hs
            .writer
            .write_message(&Message::JoinReply(JoinReply::VersionMismatch {
                local: PROTOCOL_VERSION,
                remote: version,
            }))
            .await;
        hs.writer.shutdown().await;
        return Err(NetError::VersionMismatch {
            local: PROTOCOL_VERSION,
            remote: version,
            host_id: None,
        });
    }

    let (reply, broadcast_state, outcome) = {
        let mut m = shared.membership.write().expect("membership lock");
        if !m.is_owner {
            (
                JoinReply::NotOwner,
                None,
                ConnectOutcome::JoinRejected,
            )
        } else if shared
            .revoked_static_pubs
            .read()
            .expect("revoked_static_pubs lock")
            .contains(&hs.remote_static_pub)
        {
            tracing::warn!(
                peer_id = %host.id,
                "rejecting join from previously removed member static key"
            );
            // The joiner proved the join secret and already knows it was removed (it was sent
            // the signed notice). A fixed text inside the existing `Rejected` reply: older
            // joiners show it as it is, newer ones recognise it.
            (
                JoinReply::Rejected(crate::membership::JOIN_REPLY_REMOVED.to_string()),
                None,
                ConnectOutcome::JoinRejected,
            )
        } else if !m.space_state.allow_joins {
            (
                JoinReply::JoinsClosed,
                None,
                ConnectOutcome::JoinRejected,
            )
        } else {
            match space_state_admit_member(
                &m.space_state,
                &host,
                hs.remote_static_pub,
                &shared.identity,
            ) {
                Ok(new_state) => {
                    m.space_state = new_state.clone();
                    let member_psk = m.member_psk;
                    (
                        JoinReply::Accepted {
                            space_state: new_state.clone(),
                            member_psk,
                        },
                        Some(new_state),
                        ConnectOutcome::JoinAdmitted,
                    )
                }
                Err(msg) => (
                    JoinReply::Rejected(msg),
                    None,
                    ConnectOutcome::JoinRejected,
                ),
            }
        }
    };

    let _ = hs.writer.write_message(&Message::JoinReply(reply)).await;
    hs.writer.shutdown().await;

    if let Some(new_state) = broadcast_state {
        tracing::info!(
            peer_id = %host.id,
            peer_name = %sanitize_name(&host.name, MAX_NAME_LEN, "Peer"),
            %addr,
            version = new_state.version,
            "admitted new member to Space"
        );
        // Broadcast updated owner-signed SpaceState to all existing connected members.
        let senders: Vec<PeerHandle> = {
            let guard = shared.peers.read().expect("peers lock");
            guard.values().map(|p| p.sender.clone()).collect()
        };
        let msg = Message::SpaceState(new_state.clone());
        for s in senders {
            let _ = s.send(msg.clone());
        }
        shared.send_lifecycle_event(NetEvent::SpaceStateUpdated(new_state));
    }

    Ok(outcome)
}

/// Handle an outbound Mode-Member (`0x01`) TCP connection using `member_psk`.
async fn handle_outbound_connection(
    shared: Arc<SharedState>,
    stream: TcpStream,
    addr: SocketAddr,
    expected_peer: Option<HostId>,
) -> Result<ConnectOutcome, NetError> {
    let member_psk = {
        let m = shared.membership.read().expect("membership lock");
        m.member_psk
    };

    let hs = match timeout(
        HANDSHAKE_TIMEOUT,
        noise_handshake_initiator(
            stream,
            CONN_MODE_MEMBER,
            shared.identity.noise_private(),
            &member_psk,
        ),
    )
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => return Err(err),
        Err(_) => {
            return Err(NetError::HandshakeFailed(format!(
                "handshake timed out after {}s",
                HANDSHAKE_TIMEOUT.as_secs()
            )));
        }
    };

    complete_member_connection(shared, hs, addr, true, expected_peer, None).await
}

/// Exchange encrypted `Message::Hello` (including latest signed `SpaceState`), enforce strict
/// static-key membership verification (responder verifies the initiator BEFORE sending its own
/// `Hello`, replying with `MemberRejected` if unauthorized), derive directional UDP keys bound to
/// the `XXpsk3` handshake hash, deduplicate simultaneous links, and spawn reader/writer/ping tasks.
async fn complete_member_connection(
    shared: Arc<SharedState>,
    mut hs: HandshakeResult,
    addr: SocketAddr,
    is_outbound: bool,
    expected_peer: Option<HostId>,
    inbound_guards: Option<(OwnedSemaphorePermit, InboundIpGuard)>,
) -> Result<ConnectOutcome, NetError> {
    let local_udp_port = shared.udp.local_port();

    let mut local_nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut local_nonce);

    // Initiator sends Hello first; responder reads Hello and enforces membership BEFORE sending
    // its own Hello so removed/unauthorized peers never receive our HostInfo/UDP parameters and
    // always receive `MemberRejected` cleanly.
    if is_outbound {
        let local_hello = Message::Hello {
            version: PROTOCOL_VERSION,
            host: shared.local_host_snapshot(),
            udp_port: local_udp_port,
            udp_nonce: local_nonce,
            space_state: Some(shared.membership.read().expect("membership lock").space_state.clone()),
        };
        if let Err(err) = timeout(HANDSHAKE_TIMEOUT, hs.writer.write_message(&local_hello))
            .await
            .map_err(|_| NetError::HandshakeFailed("timed out writing Hello".into()))
            .and_then(|r| r)
        {
            hs.writer.shutdown().await;
            return Err(err);
        }
    }

    let remote_msg = match timeout(HANDSHAKE_TIMEOUT, hs.reader.read_message()).await {
        Ok(Ok(msg)) => msg,
        Ok(Err(NetError::Io(ref e)))
            if is_outbound
                && (matches!(
                    e.kind(),
                    std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                ) || matches!(e.raw_os_error(), Some(10053 | 10054))) =>
        {
            hs.writer.shutdown().await;
            return Err(NetError::WrongSpaceCode(
                "peer closed connection after Noise XXpsk3 msg 3".into(),
            ));
        }
        Ok(Err(NetError::Crypto(e))) if is_outbound => {
            hs.writer.shutdown().await;
            return Err(NetError::WrongSpaceCode(e));
        }
        Ok(Err(err)) => {
            hs.writer.shutdown().await;
            return Err(err);
        }
        Err(_) => {
            hs.writer.shutdown().await;
            return Err(NetError::HandshakeFailed("timed out reading Hello".into()));
        }
    };

    let (mut remote_host, remote_udp_port, remote_nonce, remote_space_state) = match remote_msg {
        Message::Hello {
            version,
            host,
            udp_port,
            udp_nonce,
            space_state,
        } => {
            if version != PROTOCOL_VERSION {
                let known_member = space_state_has_member(
                    &shared.membership.read().expect("membership lock").space_state,
                    host.id,
                    &hs.remote_static_pub,
                );
                hs.writer.shutdown().await;
                return Err(NetError::VersionMismatch {
                    local: PROTOCOL_VERSION,
                    remote: version,
                    host_id: (known_member && host.id != shared.local_id).then_some(host.id),
                });
            }
            (host, udp_port, udp_nonce, space_state)
        }
        Message::MemberRejected {
            reason,
            space_state,
        } => {
            if let Some(st) = space_state {
                let _ = try_adopt_space_state(&shared, st);
            }
            hs.writer.shutdown().await;
            return Err(NetError::PeerRejected(format!(
                "peer rejected membership: {reason:?}"
            )));
        }
        other => {
            hs.writer.shutdown().await;
            return Err(NetError::PeerRejected(format!(
                "expected Hello as first message, got {other:?}"
            )));
        }
    };

    if expected_peer.is_some_and(|id| id != remote_host.id) {
        hs.writer.shutdown().await;
        return Err(NetError::PeerRejected("unexpected member at peer address".into()));
    }

    // If the peer sent a newer valid owner-signed SpaceState, adopt it before checking membership!
    // (Allows a newly-admitted 3rd computer to connect directly to an existing member even before
    // the owner's broadcast arrives, and propagates offline removals via gossip.)
    if let Some(incoming_state) = remote_space_state {
        if try_adopt_space_state(&shared, incoming_state).is_err() {
            hs.writer.shutdown().await;
            return Err(NetError::PeerRejected("local host was removed from Space".into()));
        }
    }

    // Enforce strict static-key membership check for BOTH local and remote against our latest
    // verified SpaceState!
    let latest_state = {
        let m = shared.membership.read().expect("membership lock");
        m.space_state.clone()
    };
    if !space_state_has_member(
        &latest_state,
        shared.local_id,
        shared.identity.noise_public(),
    ) {
        hs.writer.shutdown().await;
        return Err(NetError::PeerRejected("local host is not in Space member list".into()));
    }
    if !space_state_has_member(&latest_state, remote_host.id, &hs.remote_static_pub) {
        let _ = hs
            .writer
            .write_message(&Message::MemberRejected {
                reason: MemberRejectReason::Removed,
                space_state: Some(latest_state),
            })
            .await;
        hs.writer.shutdown().await;
        return Err(NetError::PeerRejected(format!(
            "peer {} static key is not in signed Space member list",
            remote_host.id
        )));
    }

    let peer_id = remote_host.id;
    if peer_id == shared.local_id {
        hs.writer.shutdown().await;
        return Err(NetError::PeerRejected("refusing self-connection".into()));
    }

    // Sanitize peer-supplied HostInfo metadata (names and display list bounds).
    remote_host.name = sanitize_name(&remote_host.name, MAX_NAME_LEN, "Peer");
    remote_host.displays.truncate(MAX_DISPLAYS_PER_HOST);
    for d in &mut remote_host.displays {
        d.name = sanitize_name(&d.name, MAX_NAME_LEN, "Display");
        if !d.scale.is_finite() || d.scale <= 0.0 || d.scale > 16.0 {
            d.scale = 1.0;
        }
    }

    if !is_outbound {
        let resp_hello = Message::Hello {
            version: PROTOCOL_VERSION,
            host: shared.local_host_snapshot(),
            udp_port: local_udp_port,
            udp_nonce: local_nonce,
            space_state: Some(latest_state),
        };
        if let Err(err) = timeout(HANDSHAKE_TIMEOUT, hs.writer.write_message(&resp_hello))
            .await
            .map_err(|_| NetError::HandshakeFailed("timed out writing responder Hello".into()))
            .and_then(|r| r)
        {
            hs.writer.shutdown().await;
            return Err(err);
        }
    }

    // Inbound handshake + Hello + strict membership verification are now complete; release the
    // pending-handshake permits before installing the long-lived peer link.
    drop(inbound_guards);

    if shared.is_shutdown() {
        hs.writer.shutdown().await;
        return Ok(ConnectOutcome::Shutdown);
    }

    let (init_nonce, resp_nonce) = if is_outbound {
        (&local_nonce, &remote_nonce)
    } else {
        (&remote_nonce, &local_nonce)
    };
    let udp_keys = UdpSessionKeys::derive(&hs.handshake_hash, init_nonce, resp_nonce, is_outbound);
    let local_endpoint = hs.reader.local_endpoint();
    let reader = hs.reader;
    let mut writer = hs.writer;
    let remote_static_pub = hs.remote_static_pub;

    // Canonical mesh direction: lower HostId dials (outbound), higher HostId accepts (inbound).
    let is_canonical = (shared.local_id < peer_id) == is_outbound;
    let conn_id = shared.next_conn_id.fetch_add(1, Ordering::Relaxed);

    // Deduplicate simultaneous connections atomically under the peers write lock BEFORE installing
    // UDP keys or spawning tasks.
    enum DedupDecision {
        DropDuplicate,
        Proceed(Option<Box<ActivePeer>>),
    }

    let decision = {
        let mut peers = shared.peers.write().expect("peers lock");
        if let Some(existing) = peers.get(&peer_id) {
            if !is_canonical && existing.is_canonical {
                tracing::debug!(
                    %peer_id,
                    %addr,
                    is_outbound,
                    "dropping duplicate non-canonical peer connection"
                );
                DedupDecision::DropDuplicate
            } else if is_canonical
                && !existing.is_canonical
                && existing.is_healthy(shared.peer_timeout)
            {
                tracing::debug!(
                    %peer_id,
                    %addr,
                    is_outbound,
                    "keeping existing healthy non-canonical peer connection"
                );
                DedupDecision::DropDuplicate
            } else {
                DedupDecision::Proceed(peers.remove(&peer_id).map(Box::new))
            }
        } else {
            DedupDecision::Proceed(None)
        }
    };

    let replaced_old = match decision {
        DedupDecision::DropDuplicate => {
            writer.shutdown().await;
            return Ok(ConnectOutcome::Deduplicated(peer_id));
        }
        DedupDecision::Proceed(old) => old,
    };

    if let Some(old) = replaced_old {
        tracing::debug!(
            %peer_id,
            old_conn_id = old.conn_id,
            new_conn_id = conn_id,
            "replacing existing peer connection"
        );
        old.terminate_and_release(&shared.udp, shared.input_handler.as_ref());
        shared.send_lifecycle_event(NetEvent::PeerLinkReplaced { host_id: peer_id });
    }

    let conn_start = Instant::now();
    let (hi_tx, hi_rx) = mpsc::channel::<(Instant, Message)>(PEER_HI_QUEUE_CAP);
    let (lo_tx, lo_rx) = mpsc::channel::<(Instant, Message)>(PEER_LO_QUEUE_CAP);
    let tcp_motion_pending = Arc::new(Mutex::new(None));
    let tcp_motion_notify = Arc::new(Notify::new());
    let ewma_us = Arc::new(AtomicU64::new(LATENCY_UNSET));
    let last_rx_ms = Arc::new(AtomicU64::new(0));
    let rtt_recorder = Arc::new(Mutex::new(RingRecorder::default()));
    let rtt_jitter = Arc::new(Mutex::new(RttJitterTracker::default()));
    let metrics = Arc::new(PeerLinkMetrics::new());
    let alive = Arc::new(Mutex::new(true));
    let cancel = Arc::new(Notify::new());
    let evict_msg = Arc::new(Mutex::new(None));
    let evict_notify = Arc::new(Notify::new());
    let pending_pings = Arc::new(Mutex::new(PendingPings::default()));

    let udp_rx_session_id = udp_keys.rx_session_id;
    let udp_target = normalize_udp_target(shared.udp.local_addr(), addr.ip(), remote_udp_port);
    let (udp_tx, udp_rx) = shared.udp.register_peer(
        peer_id,
        conn_id,
        udp_keys,
        addr.ip(),
        udp_target,
        conn_start,
        Arc::clone(&last_rx_ms),
        Arc::clone(&alive),
        Arc::clone(&metrics),
    )?;

    let sender = PeerHandle {
        host_id: peer_id,
        conn_id,
        os: remote_host.os,
        hi_tx,
        lo_tx,
        udp_tx: Arc::clone(&udp_tx),
        udp_rx: Arc::clone(&udp_rx),
        tcp_motion_pending: Arc::clone(&tcp_motion_pending),
        tcp_motion_notify: Arc::clone(&tcp_motion_notify),
        ewma_us: Arc::clone(&ewma_us),
        rtt_jitter: Arc::clone(&rtt_jitter),
        metrics: Arc::clone(&metrics),
    };

    // Notify fast-path input handler synchronously BEFORE spawning reader_task so `peer_routes`
    // is guaranteed populated before the very first incoming Focus or input message arrives.
    if let Some(ref handler) = shared.input_handler {
        handler(
            peer_id,
            NetInputEvent::Connected {
                os: remote_host.os,
                sender: sender.clone(),
            },
            None,
        );
    }

    // Spawn dedicated priority writer task (strict priority: hi_rx > coalesced TCP motion > lo_rx).
    let writer_shared = Arc::clone(&shared);
    let writer_cancel = Arc::clone(&cancel);
    let writer_evict_msg = Arc::clone(&evict_msg);
    let writer_evict_notify = Arc::clone(&evict_notify);
    let writer_motion = Arc::clone(&tcp_motion_pending);
    let writer_motion_notify = Arc::clone(&tcp_motion_notify);
    let writer_metrics = Arc::clone(&metrics);
    let writer_task = tokio::spawn(async move {
        peer_writer_loop(
            writer_shared,
            peer_id,
            conn_id,
            writer,
            hi_rx,
            lo_rx,
            writer_motion,
            writer_motion_notify,
            writer_metrics,
            writer_cancel,
            writer_evict_msg,
            writer_evict_notify,
        )
        .await;
    });

    // Spawn heartbeat Ping + asymmetric UDP fallback monitor task.
    let ping_interval = shared.ping_interval;
    let udp_fallback_timeout = shared.udp_fallback_timeout;
    let ping_sender = sender.clone();
    let ping_cancel = Arc::clone(&cancel);
    let ping_ewma = Arc::clone(&ewma_us);
    let ping_udp_tx = Arc::clone(&udp_tx);
    let ping_pending = Arc::clone(&pending_pings);
    let ping_metrics = Arc::clone(&metrics);
    let ping_shared = Arc::clone(&shared);
    let ping_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(ping_interval);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_tick: Option<Instant> = None;
        let mut control_seen = (ping_metrics.tcp_rx_count(), Instant::now());
        let mut control_silent_reported = false;
        loop {
            tokio::select! {
                _ = ping_cancel.notified() => break,
                _ = ping_udp_tx.local_udp_rx_notify.notified() => {
                    // Immediately inform peer over TCP that we received its UDP datagram and reset
                    // the periodic timer to avoid sending a redundant back-to-back Ping.
                    interval.reset();
                    last_tick = Some(Instant::now());
                    let t = ping_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_ping(conn_start, &ping_metrics.gauges);
                    if ping_sender
                        .send(Message::Ping {
                            t,
                            udp_rx_seen: ping_udp_tx.is_local_udp_rx_seen(udp_fallback_timeout),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let now = Instant::now();
                    if let Some(prev) = last_tick {
                        let late_us = now
                            .saturating_duration_since(prev)
                            .saturating_sub(ping_interval)
                            .as_micros() as u64;
                        ping_metrics.record_net_wake_late_us(late_us);
                    }
                    last_tick = Some(now);
                    // The peer pings on the stream as often as this task does, so a count
                    // that stands still for this long is a stream that stands still.
                    let control_count = ping_metrics.tcp_rx_count();
                    if control_count != control_seen.0 {
                        control_seen = (control_count, now);
                        control_silent_reported = false;
                    } else if !control_silent_reported
                        && ping_shared
                            .held_key_guard
                            .is_some_and(|guard| now.duration_since(control_seen.1) >= guard)
                    {
                        control_silent_reported = true;
                        if let Some(handler) = &ping_shared.input_handler {
                            handler(peer_id, NetInputEvent::ControlSilent, None);
                        }
                    }
                    #[cfg(all(test, feature = "input-bench"))]
                    input_trace::TIMER_WAKES[2].fetch_add(1, Ordering::Relaxed);
                    // Asymmetric UDP firewall detection: fall back to TCP motion whenever the PEER
                    // reports it is NOT receiving OUR UDP (`!is_peer_udp_rx_seen()`) after
                    // `udp_fallback_timeout` while TCP pings are flowing!
                    if !ping_udp_tx.is_fallback_active()
                        && !ping_udp_tx.is_peer_udp_rx_seen()
                        && ping_ewma.load(Ordering::Relaxed) != LATENCY_UNSET
                        && conn_start.elapsed() >= udp_fallback_timeout
                    {
                        ping_udp_tx.set_fallback_active(true);
                        tracing::warn!(
                            %peer_id,
                            timeout_ms = udp_fallback_timeout.as_millis(),
                            "peer reports no UDP received while pings flow; falling back to TCP for Motion"
                        );
                    }

                    let t = ping_pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_ping(conn_start, &ping_metrics.gauges);
                    if ping_sender
                        .send(Message::Ping {
                            t,
                            udp_rx_seen: ping_udp_tx.is_local_udp_rx_seen(udp_fallback_timeout),
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    // Spawn dedicated reader task with heartbeat timeout detection.
    let reader_shared = Arc::clone(&shared);
    let reader_sender = sender.clone();
    let reader_udp_tx = Arc::clone(&udp_tx);
    let reader_cancel = Arc::clone(&cancel);
    let reader_ewma = Arc::clone(&ewma_us);
    let reader_rtt = Arc::clone(&rtt_recorder);
    let reader_jitter = Arc::clone(&rtt_jitter);
    let reader_metrics = Arc::clone(&metrics);
    let reader_last_rx = Arc::clone(&last_rx_ms);
    let reader_alive = Arc::clone(&alive);
    let reader_pending_pings = Arc::clone(&pending_pings);
    let reader_task = tokio::spawn(async move {
        peer_reader_loop(
            reader_shared,
            peer_id,
            conn_id,
            reader,
            reader_sender,
            reader_udp_tx,
            conn_start,
            reader_ewma,
            reader_rtt,
            reader_jitter,
            reader_metrics,
            reader_last_rx,
            reader_alive,
            reader_pending_pings,
            reader_cancel,
        )
        .await;
    });

    let active = ActivePeer {
        conn_id,
        is_canonical,
        is_outbound,
        local_endpoint,
        remote_ip: IpBackoffTracker::normalize_ip(addr.ip()),
        remote_port: addr.port(),
        host: remote_host.clone(),
        static_pub: remote_static_pub,
        sender: sender.clone(),
        udp_rx_session_id,
        udp_tx,
        udp_rx,
        rtt_recorder,
        rtt_jitter,
        metrics,
        connected_at: conn_start,
        last_rx_ms,
        ewma_us,
        alive,
        cancel,
        evict_msg,
        evict_notify,
        reader_task,
        writer_task,
        ping_task,
    };

    let raced_old = {
        let mut peers = shared.peers.write().expect("peers lock");
        if shared.is_shutdown() {
            active.abort(&shared.udp);
            return Ok(ConnectOutcome::Shutdown);
        }
        peers.insert(peer_id, active)
    };
    if let Some(raced) = raced_old {
        raced.terminate_and_release(&shared.udp, shared.input_handler.as_ref());
        shared.send_lifecycle_event(NetEvent::PeerLinkReplaced { host_id: peer_id });
    }

    if is_outbound {
        shared.record_authenticated_addr(peer_id, addr);
    }
    if let Some(lan) = &shared.dial_lan {
        lan.authenticated(peer_id, addr, is_outbound, remote_udp_port);
    }

    shared.send_lifecycle_event(NetEvent::PeerConnected {
        host: remote_host,
        addr,
        remote_static_pub,
        sender,
    });

    Ok(ConnectOutcome::Installed(peer_id))
}

#[allow(clippy::too_many_arguments)]
async fn peer_writer_loop(
    shared: Arc<SharedState>,
    peer_id: HostId,
    conn_id: u64,
    mut writer: NoiseWriter,
    mut hi_rx: mpsc::Receiver<(Instant, Message)>,
    mut lo_rx: mpsc::Receiver<(Instant, Message)>,
    tcp_motion_pending: Arc<Mutex<Option<(Instant, Motion)>>>,
    tcp_motion_notify: Arc<Notify>,
    metrics: Arc<PeerLinkMetrics>,
    cancel: Arc<Notify>,
    evict_msg: Arc<Mutex<Option<Message>>>,
    evict_notify: Arc<Notify>,
) {
    let reason = loop {
        // Check if an eviction notice was queued before selecting.
        let pending_evict = {
            let mut slot = evict_msg.lock().unwrap_or_else(|e| e.into_inner());
            slot.take()
        };
        if let Some(final_msg) = pending_evict {
            let _ = timeout(Duration::from_millis(500), writer.write_message(&final_msg)).await;
            break None;
        }

        // Strict priority:
        // 1. High-priority input/focus/control channel (`hi_rx`)
        // 2. Coalesced TCP fallback Motion (`tcp_motion_pending`, latest cum wins)
        // 3. Low-priority bulk channel (`lo_rx`: Layout, Displays, SpaceOptions, Clipboard)
        let pending_motion = {
            let mut slot = tcp_motion_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            slot.take()
        };
        let (enqueued_at, msg) = if let Ok(m) = hi_rx.try_recv() {
            if let Some(m_pending) = pending_motion {
                let mut slot = tcp_motion_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if slot.is_none() {
                    *slot = Some(m_pending);
                }
            }
            m
        } else if let Some((ts, motion)) = pending_motion {
            (ts, Message::Motion(motion))
        } else {
            tokio::select! {
                biased;
                _ = evict_notify.notified() => {
                    let final_msg = {
                        let mut slot = evict_msg.lock().unwrap_or_else(|e| e.into_inner());
                        slot.take()
                    };
                    if let Some(final_msg) = final_msg {
                        let _ = timeout(Duration::from_millis(500), writer.write_message(&final_msg)).await;
                    }
                    break None;
                }
                _ = cancel.notified() => break None,
                res = hi_rx.recv() => match res {
                    Some(m) => m,
                    None => break None,
                },
                _ = tcp_motion_notify.notified() => {
                    let taken = {
                        let mut slot = tcp_motion_pending
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        slot.take()
                    };
                    match taken {
                        Some((ts, m)) => (ts, Message::Motion(m)),
                        None => continue,
                    }
                }
                res = lo_rx.recv() => match res {
                    Some(m) => m,
                    None => break None,
                },
            }
        };

        let write_started = Instant::now();
        metrics.record_tcp_queue_wait_us(
            write_started.saturating_duration_since(enqueued_at).as_micros() as u64,
        );
        #[cfg(feature = "input-bench")]
        input_trace::writer_queue(&msg, hi_rx.len());
        let bytes_before = writer.bytes_written();
        if let Err(err) = writer.write_message(&msg).await {
            break Some(format!("write failed: {err}"));
        }
        metrics.record_tcp_write_us(write_started.elapsed().as_micros() as u64);
        metrics.record_tcp_tx(writer.bytes_written().saturating_sub(bytes_before));
        match msg {
            Message::Ping { udp_rx_seen, .. } => metrics.gauges.confirm(true, false, udp_rx_seen),
            Message::Pong { udp_rx_seen, .. } => metrics.gauges.confirm(true, true, udp_rx_seen),
            _ => {}
        }
    };

    writer.shutdown().await;
    if let Some(r) = reason {
        teardown_peer(&shared, peer_id, conn_id, r, false);
    }
}

#[allow(clippy::too_many_arguments)]
async fn peer_reader_loop(
    shared: Arc<SharedState>,
    peer_id: HostId,
    conn_id: u64,
    mut reader: NoiseReader,
    sender: PeerHandle,
    udp_tx: Arc<UdpPeerTx>,
    conn_start: Instant,
    ewma_us: Arc<AtomicU64>,
    rtt_recorder: Arc<Mutex<RingRecorder>>,
    rtt_jitter: Arc<Mutex<RttJitterTracker>>,
    metrics: Arc<PeerLinkMetrics>,
    last_rx_ms: Arc<AtomicU64>,
    alive: Arc<Mutex<bool>>,
    pending_pings: Arc<Mutex<PendingPings>>,
    cancel: Arc<Notify>,
) {
    let peer_timeout = shared.peer_timeout;
    let peer_timeout_ms = peer_timeout.as_millis().max(1) as u64;
    let control_timeout_ms = shared.control_timeout.map(|limit| limit.as_millis().max(1) as u64);
    let mut last_control_rx = Instant::now();
    let watchdog = tokio::time::sleep(peer_timeout);
    tokio::pin!(watchdog);
    let mut last_pong_sent: Option<Instant> = None;
    let mut last_tcp_motion: Option<Instant> = None;

    enum ReadStep {
        Cancelled,
        Message(Box<Message>),
        Error(NetError),
        TimedOut(u64),
        ControlStalled(u64),
    }

    let reason = loop {
        // Keep `read_fut` pinned across watchdog ticks (never cancel/drop a mid-frame
        // `NoiseReader::read_message`) and check `last_rx_ms` so ANY received traffic — either
        // TCP or authenticated UDP — keeps the peer link alive!
        let read_fut = reader.read_message();
        tokio::pin!(read_fut);
        let step = loop {
            tokio::select! {
                _ = cancel.notified() => break ReadStep::Cancelled,
                res = &mut read_fut => break match res {
                    Ok(msg) => ReadStep::Message(Box::new(msg)),
                    Err(err) => ReadStep::Error(err),
                },
                _ = &mut watchdog => {
                    #[cfg(all(test, feature = "input-bench"))]
                    input_trace::TIMER_WAKES[3].fetch_add(1, Ordering::Relaxed);
                    let elapsed_ms = conn_start.elapsed().as_millis() as u64;
                    let last_rx = last_rx_ms.load(Ordering::Relaxed);
                    let silent_ms = elapsed_ms.saturating_sub(last_rx);
                    if silent_ms >= peer_timeout_ms {
                        break ReadStep::TimedOut(silent_ms);
                    }
                    // Datagrams prove the path, not the stream. Both sides ping on the stream
                    // every `ping_interval`, so one that brings nothing for this long carries
                    // no keys, buttons or focus either, and a fresh connection is the only way
                    // past a sender that waits longer and longer between retransmissions.
                    let control_silent_ms = last_control_rx.elapsed().as_millis() as u64;
                    let mut wait_ms = peer_timeout_ms - silent_ms;
                    if let Some(limit_ms) = control_timeout_ms {
                        if control_silent_ms >= limit_ms {
                            break ReadStep::ControlStalled(control_silent_ms);
                        }
                        wait_ms = wait_ms.min(limit_ms - control_silent_ms);
                    }
                    watchdog.as_mut().reset(tokio::time::Instant::now()
                        + Duration::from_millis(wait_ms));
                }
            }
        };

        if matches!(step, ReadStep::Message(_)) {
            last_control_rx = Instant::now();
            metrics.record_tcp_rx();
            udp_tx.record_inbound(&last_rx_ms, conn_start.elapsed());
        }
        match step {
            ReadStep::Cancelled => break None,
            ReadStep::Message(msg) => match *msg {
                Message::Ping { t, udp_rx_seen } => {
                    metrics.gauges.confirm(false, false, udp_rx_seen);
                    let now = Instant::now();
                    udp_tx.set_peer_udp_rx_seen(udp_rx_seen);
                    if last_pong_sent.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= MIN_PONG_REPLY_INTERVAL
                    }) {
                        last_pong_sent = Some(now);
                        let _ = sender.send(Message::Pong {
                            t,
                            udp_rx_seen: udp_tx.is_local_udp_rx_seen(shared.udp_fallback_timeout),
                        });
                    }
                }
                Message::Pong { t, udp_rx_seen } => {
                    metrics.gauges.confirm(false, true, udp_rx_seen);
                    let Some(sent_at) = pending_pings
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .observe_pong(t, last_control_rx, &metrics.gauges)
                    else {
                        metrics.gauges.pong_rejected();
                        continue;
                    };
                    udp_tx.set_peer_udp_rx_seen(udp_rx_seen);
                    let rtt_us = sent_at.elapsed().as_micros() as u64;
                    update_ewma(&ewma_us, rtt_us);
                    metrics.record_rtt_us(rtt_us);
                    metrics.record_delay_sample(sent_at, rtt_us as i64, false);
                    rtt_recorder
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_us(rtt_us);
                    rtt_jitter
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .record_rtt_us(rtt_us);
                }
                Message::SpaceState(incoming) => {
                    if try_adopt_space_state(&shared, incoming).is_err() {
                        break Some(("removed from space".to_string(), false));
                    }
                }
                Message::MemberRejected {
                    reason: _,
                    space_state,
                } => {
                    if let Some(st) = space_state {
                        let _ = try_adopt_space_state(&shared, st);
                    }
                    break Some(("removed from space".to_string(), false));
                }
                Message::Hello { .. } | Message::JoinRequest { .. } | Message::JoinReply(_) => {
                    // Ignore unexpected handshake/join messages on an active member link.
                }
                message => {
                    if matches!(message, Message::Motion(_)) {
                        let now = Instant::now();
                        if let Some(prev) = last_tcp_motion {
                            let dt = now.saturating_duration_since(prev);
                            if dt < Duration::from_millis(100) {
                                metrics.record_motion_gap_us(dt.as_micros() as u64);
                            }
                        }
                        last_tcp_motion = Some(now);
                        if matches!(&message, Message::Motion(m) if m.seq != 0 && m.epoch != 0) {
                            metrics.gauges.motion(true, last_control_rx);
                        }
                    }
                    if is_input_message(&message) {
                        if let Some(ref handler) = shared.input_handler {
                            let alive_guard = alive.lock().unwrap_or_else(|e| e.into_inner());
                            if !*alive_guard {
                                break None;
                            }
                            // Multipath: held while the message is handed on, so that an
                            // early key datagram cannot slip in between. An event whose
                            // datagram copy was already applied is dropped here.
                            let _lane = if sender.udp_rx.multipath() {
                                let mut lane = sender
                                    .udp_rx
                                    .reliable_rx
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner());
                                if !lane.take_stream(&message) {
                                    continue;
                                }
                                Some(lane)
                            } else {
                                None
                            };
                            let receipt = metrics.gauges.for_message(last_control_rx, &message);
                            match message {
                                Message::Motion(m) => handler(peer_id, NetInputEvent::Motion(m), receipt),
                                other => handler(peer_id, NetInputEvent::Message(other), receipt),
                            }
                            continue;
                        }
                    }
                    let send_res = tokio::select! {
                        _ = cancel.notified() => break None,
                        res = shared.events_tx.send(NetEvent::Message {
                            from: peer_id,
                            message,
                        }) => res,
                    };
                    if send_res.is_err() {
                        break None;
                    }
                }
            },
            ReadStep::Error(err) => {
                break Some((format!("connection closed: {err}"), false));
            }
            ReadStep::TimedOut(silent_ms) => {
                let reason = format!(
                    "heartbeat timeout ({silent_ms} ms without TCP or UDP traffic; limit {peer_timeout_ms} ms)"
                );
                break Some((reason, true));
            }
            ReadStep::ControlStalled(silent_ms) => {
                let reason = format!(
                    "control stream stalled ({silent_ms} ms without TCP traffic while datagrams still arrive)"
                );
                break Some((reason, true));
            }
        }
    };

    if let Some((reason, timed_out)) = reason {
        teardown_peer(&shared, peer_id, conn_id, reason, timed_out);
    }
}

/// Environment switch for the control-stream limit, in milliseconds. `0` restores the rule
/// before it existed: any traffic, datagrams included, keeps a link whose stream is dead.
pub const CONTROL_TIMEOUT_ENV: &str = "SEAM_CONTROL_TIMEOUT_MS";

/// How long the control stream may bring nothing before the link is rebuilt: one and a half
/// peer timeouts by default. A stream that lost segments in an outage shorter than the peer
/// timeout gets them through on the sender's fourth retransmission, about 4.5 s after the
/// first loss; the limit sits above that, so such an outage is still ridden out.
///
/// Silence on the stream means something only where pings are expected on it, so the limit
/// is never less than four ping intervals.
fn control_stall_limit(
    peer_timeout: Duration,
    ping_interval: Duration,
    env: Option<&str>,
) -> Option<Duration> {
    match env.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(ms) => Some(Duration::from_millis(ms)),
        None => Some((peer_timeout + peer_timeout / 2).max(ping_interval * 4)),
    }
}

/// Environment switch for the held-key guard, in milliseconds. `0` restores the rule before
/// it existed: a key stays down on the receiving computer until its release arrives or the
/// link ends.
pub const HELD_KEY_GUARD_ENV: &str = "SEAM_HELD_KEY_GUARD_MS";

/// One second: more than twice the longest radio absence measured on hardware (420 ms), so
/// a key the user really holds survives those, and short enough that a key whose release is
/// stuck in the stream repeats for about half a second and not for four.
const DEFAULT_HELD_KEY_GUARD: Duration = Duration::from_secs(1);

/// Never less than four ping intervals: silence means something only where pings are expected.
fn held_key_guard(ping_interval: Duration, env: Option<&str>) -> Option<Duration> {
    match env.and_then(|value| value.trim().parse::<u64>().ok()) {
        Some(0) => None,
        Some(ms) => Some(Duration::from_millis(ms)),
        None => Some(DEFAULT_HELD_KEY_GUARD.max(ping_interval * 4)),
    }
}

fn update_ewma(slot: &AtomicU64, sample_us: u64) {
    let prev = slot.load(Ordering::Relaxed);
    let next = if prev == LATENCY_UNSET {
        sample_us
    } else {
        (EWMA_ALPHA * sample_us as f64 + (1.0 - EWMA_ALPHA) * prev as f64).round() as u64
    };
    slot.store(next, Ordering::Relaxed);
}

fn teardown_peer(
    shared: &Arc<SharedState>,
    peer_id: HostId,
    conn_id: u64,
    reason: String,
    timed_out: bool,
) {
    let removed = {
        let mut peers = shared.peers.write().expect("peers lock");
        match peers.get(&peer_id) {
            Some(p) if p.conn_id == conn_id => peers.remove(&peer_id),
            _ => None,
        }
    };

    if let Some(peer) = removed {
        peer.terminate_and_release(&shared.udp, shared.input_handler.as_ref());
        if !shared.is_shutdown() {
            shared.send_lifecycle_event(NetEvent::PeerDisconnected {
                host_id: peer_id,
                conn_id: peer.conn_id,
                timed_out,
                reason,
            });
            shared.wake_dialers_for(peer_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    mod dial_lan;

    #[test]
    fn gauge_ninth_and_65th_ping_do_not_extend_the_real_window() {
        for count in [9, 65] {
            let g = crate::gauges::Gauges::default();
            let start = Instant::now();
            let mut p = PendingPings::default();
            let ids: Vec<_> = (0..count).map(|_| p.record_ping(start, &g)).collect();
            let at = Instant::now() + Duration::from_secs(3);
            assert!(p.observe_pong(ids[0], at, &g).is_none());
            assert!(p.observe_pong(ids[count - 1], at, &g).is_some());
            assert!(p.observe_pong(ids[count - 1], at, &g).is_none());
            let s = g.take(at);
            if count == 9 {
                assert!(s.late_rtt_max_us >= 3_000_000);
                assert_eq!((s.unmatched_n, s.overwritten_n), (1, 0));
            } else {
                assert_eq!((s.unmatched_n, s.overwritten_n, s.late_rtt_max_us), (2, 1, -1));
            }
        }
    }
    use crate::discovery::DiscoveredPeer;
    use crate::membership::{create_initial_space_state, generate_member_psk};
    use crate::SpaceSecret;
    use std::net::Ipv4Addr;
    use std::sync::atomic::AtomicUsize;
    use uuid::Uuid;

    fn sample_host(n: u128, name: &str, os: Os) -> HostInfo {
        HostInfo {
            id: Uuid::from_u128(n),
            name: name.to_string(),
            os,
            displays: Vec::new(),
        }
    }

    fn two_member_setup() -> (
        (HostInfo, NodeIdentity, SpaceMembership),
        (HostInfo, NodeIdentity, SpaceMembership),
    ) {
        let host_a = sample_host(1, "MemberA", Os::Windows);
        let host_b = sample_host(2, "OwnerB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let secret = SpaceSecret::from_code_and_password("M3RG3-T3ST1", None).unwrap();
        let member_psk = generate_member_psk();
        let st0 = create_initial_space_state(&host_b, "TestSpace".into(), false, &id_b);
        let st1 = space_state_admit_member(&st0, &host_a, *id_a.noise_public(), &id_b).unwrap();

        let mem_b = SpaceMembership {
            space_state: st1.clone(),
            member_psk,
            join_psk: Some(*secret.psk()),
            join_code_tag_hex: Some(secret.code_tag_hex()),
            is_owner: true,
        };
        let mem_a = SpaceMembership {
            space_state: st1,
            member_psk,
            join_psk: None,
            join_code_tag_hex: None,
            is_owner: false,
        };
        ((host_a, id_a, mem_a), (host_b, id_b, mem_b))
    }

    fn local_net_config(host: HostInfo, identity: NodeIdentity, membership: SpaceMembership) -> NetConfig {
        let mut cfg = NetConfig::new(host, identity, membership);
        cfg.bind_addr = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
        cfg.port = 0;
        cfg.enable_mdns = false;
        cfg
    }

    #[tokio::test]
    async fn mdns_poisoning_preserves_last_authenticated_addr_and_caps_candidates() {
        let ((host_a, id_a, mem_a), (host_b, id_b, mem_b)) = two_member_setup();
        let (node_b, _rx_b) = NetNode::start(local_net_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();
        let (node_a, _rx_a) = NetNode::start(local_net_config(host_a, id_a, mem_a))
            .await
            .unwrap();

        let real_b = node_b.local_addr();
        let connected = node_a.connect_manual_wait(real_b).await.unwrap();
        assert_eq!(connected, host_b.id);

        // Flood spoofed mDNS updates with 10 fake LAN IPs plus a loopback address.
        let fake_addrs_1: Vec<SocketAddr> = (1..=6)
            .map(|i| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 99, i)), 24800))
            .chain(std::iter::once(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                12345,
            )))
            .collect();
        apply_mdns_discovered_peer(
            &node_a.shared,
            DiscoveredPeer {
                host_id: host_b.id,
                name: "Spoof1".into(),
                os: Some(Os::MacOs),
                version: PROTOCOL_VERSION,
                is_owner: true,
                addrs: fake_addrs_1,
            },
        );

        let fake_addrs_2: Vec<SocketAddr> = (7..=14)
            .map(|i| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 99, i)), 24800))
            .collect();
        apply_mdns_discovered_peer(
            &node_a.shared,
            DiscoveredPeer {
                host_id: host_b.id,
                name: "Spoof2".into(),
                os: Some(Os::MacOs),
                version: PROTOCOL_VERSION,
                is_owner: true,
                addrs: fake_addrs_2,
            },
        );

        let addrs = node_a
            .shared
            .discovered_addrs
            .lock()
            .unwrap()
            .get(&host_b.id)
            .cloned()
            .unwrap_or_default();
        assert!(
            addrs.len() <= MAX_DISCOVERED_ADDRS_PER_PEER,
            "candidates must be capped at {MAX_DISCOVERED_ADDRS_PER_PEER}, got {}",
            addrs.len()
        );
        assert_eq!(
            addrs.first().copied(),
            Some(real_b),
            "last authenticated address {real_b} must remain first; got {addrs:?}"
        );
        assert!(
            !addrs.contains(&SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 12345)),
            "loopback address learned from mDNS must be rejected; got {addrs:?}"
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn unauthenticated_mdns_does_not_reset_dial_backoff() {
        let ((host_a, id_a, mem_a), (host_b, _id_b, _mem_b)) = two_member_setup();
        let (node_a, _rx_a) = NetNode::start(local_net_config(host_a, id_a, mem_a))
            .await
            .unwrap();

        // Bind a fake listener that immediately closes every connection so outbound dials fail
        // quickly and enter exponential backoff (100ms, 200ms, 400ms, 800ms...).
        let fake_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fake_addr = fake_listener.local_addr().unwrap();
        let accept_count = Arc::new(AtomicUsize::new(0));
        let count_bg = Arc::clone(&accept_count);
        let accept_task = tokio::spawn(async move {
            while let Ok((stream, _)) = fake_listener.accept().await {
                count_bg.fetch_add(1, Ordering::Relaxed);
                drop(stream);
            }
        });

        // Seed the dialer with the explicit loopback address and start it.
        node_a
            .shared
            .discovered_addrs
            .lock()
            .unwrap()
            .insert(host_b.id, vec![fake_addr]);
        ensure_peer_dialer(Arc::clone(&node_a.shared), host_b.id);

        // Wait for the initial dial attempt to hit the listener.
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Spam 20 unauthenticated mDNS hint wakes every 35ms (~700ms total).
        // Under exponential backoff (100 + 200 + 400 = 700ms), there should be at most ~4 dials.
        // If mDNS hints reset backoff / woke the sleep, there would be ~15-20 dials!
        for _ in 0..20 {
            ensure_peer_dialer_with_source(Arc::clone(&node_a.shared), host_b.id, false);
            tokio::time::sleep(Duration::from_millis(35)).await;
        }

        let dials = accept_count.load(Ordering::Relaxed);
        assert!(
            dials <= 6,
            "spoofed mDNS updates must not reset dial backoff (saw {dials} dials in 700ms)"
        );

        accept_task.abort();
        node_a.shutdown();
    }

    /// The connection matrix: a computer that got a new address was reached 1.2 s after the
    /// address was known, because the old one was given its whole connect timeout first.
    #[tokio::test]
    async fn an_address_nobody_answers_at_does_not_hold_up_the_next_one() {
        let live = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (live_addr, second_addr) = (live.local_addr().unwrap(), second.local_addr().unwrap());
        // Documentation range: nothing answers there, and nothing refuses either.
        let dead: SocketAddr = "192.0.2.1:24800".parse().unwrap();

        let started = Instant::now();
        let (addr, _stream) =
            connect_first(&[dead, live_addr], dial_stagger(None)).await.expect("the live address");
        assert_eq!(addr, live_addr);
        assert!(
            started.elapsed() < DIAL_CONNECT_TIMEOUT / 2,
            "the live address waited {:?} for the dead one",
            started.elapsed()
        );
        // The preferred address still wins when it answers.
        let (addr, _stream) =
            connect_first(&[live_addr, second_addr], dial_stagger(None)).await.unwrap();
        assert_eq!(addr, live_addr);
        // Nothing answers anywhere: every attempt gets its whole timeout and then it is over.
        assert!(connect_first(&[dead], dial_stagger(None)).await.is_none());
        assert!(connect_first(&[], dial_stagger(None)).await.is_none());
        // The old rule, one after another.
        assert_eq!(dial_stagger(Some("0")), None);
        let (addr, _stream) = connect_first(&[live_addr, second_addr], None).await.unwrap();
        assert_eq!(addr, live_addr);
    }

    #[test]
    fn held_keys_that_repeat_are_let_go_after_a_second_of_stream_silence() {
        assert_eq!(held_key_guard(DEFAULT_PING_INTERVAL, None), Some(Duration::from_secs(1)));
        // More than twice the longest radio absence measured on hardware.
        assert!(held_key_guard(DEFAULT_PING_INTERVAL, None).unwrap() > Duration::from_millis(2 * 420));
        assert_eq!(held_key_guard(DEFAULT_PING_INTERVAL, Some("0")), None, "the old rule");
        assert_eq!(held_key_guard(DEFAULT_PING_INTERVAL, Some("600")), Some(Duration::from_millis(600)));
        assert_eq!(held_key_guard(Duration::from_secs(10), None), Some(Duration::from_secs(40)));
    }

    #[test]
    fn the_control_stream_gets_one_and_a_half_peer_timeouts() {
        let (peer_timeout, ping) = (DEFAULT_PEER_TIMEOUT, DEFAULT_PING_INTERVAL);
        assert_eq!(control_stall_limit(peer_timeout, ping, None), Some(Duration::from_secs(6)));
        // A stream that lost segments in an outage the peer timeout rides out moves again
        // 4.5 s after the first loss (retransmissions at 0.3, 0.9, 2.1 and 4.5 s).
        assert!(control_stall_limit(peer_timeout, ping, None).unwrap() > Duration::from_millis(4_500));
        assert_eq!(control_stall_limit(peer_timeout, ping, Some("0")), None, "the old rule");
        assert_eq!(
            control_stall_limit(peer_timeout, ping, Some(" 2500 ")),
            Some(Duration::from_millis(2_500))
        );
        assert_eq!(control_stall_limit(peer_timeout, ping, Some("soon")), Some(Duration::from_secs(6)));
        // Pings rarer than the limit say nothing about the stream between them.
        assert_eq!(
            control_stall_limit(Duration::from_millis(350), Duration::from_secs(10), None),
            Some(Duration::from_secs(40))
        );
    }

    #[test]
    fn merge_peer_addrs_pins_last_good_and_allows_roam_when_full() {
        let good = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 24800);
        let spoofed: Vec<SocketAddr> = (1..=7)
            .map(|i| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 50, i)), 24800))
            .collect();
        let existing: Vec<SocketAddr> = std::iter::once(good).chain(spoofed).collect();
        let roamed = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)), 24800);
        let loopback = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 24800);

        let merged = merge_peer_addrs(
            &existing,
            &[roamed, loopback],
            Some(good),
            MAX_DISCOVERED_ADDRS_PER_PEER,
        );
        assert_eq!(merged.len(), MAX_DISCOVERED_ADDRS_PER_PEER);
        assert_eq!(merged[0], good, "last_good must stay pinned at index 0");
        assert!(merged.contains(&roamed), "legitimate roam addr must be admitted");
        assert!(!merged.contains(&loopback), "loopback mDNS addr must be dropped");
    }

    #[tokio::test]
    async fn non_owner_rejects_conn_mode_join_before_msg2() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let ((host_a, id_a, mut mem_a), _) = two_member_setup();
        // Even if a stale join_psk were somehow present on a non-owner SpaceMembership,
        // a non-owner MUST reject CONN_MODE_JOIN immediately after reading the mode byte.
        mem_a.join_psk = Some([0x42; 32]);
        assert!(!mem_a.is_owner);

        let (non_owner, _rx) = NetNode::start(local_net_config(host_a, id_a, mem_a))
            .await
            .unwrap();
        let addr = non_owner.local_addr();

        // Send ONLY the 1-byte CONN_MODE_JOIN header (no PAKE bytes at all) to prove the
        // non-owner closes immediately BEFORE reading or sending any PAKE bytes (SEAM-08-12).
        let mut stream_mode_only = TcpStream::connect(addr).await.unwrap();
        stream_mode_only.write_all(&[CONN_MODE_JOIN]).await.unwrap();
        let mut resp_mode_only = [0u8; 16];
        let n_mode = tokio::time::timeout(Duration::from_secs(1), stream_mode_only.read(&mut resp_mode_only))
            .await
            .expect("non-owner must close immediately after mode byte without waiting for PAKE bytes");
        match n_mode {
            Ok(0) | Err(_) => {}
            Ok(bytes) => panic!(
                "non-owner must close CONN_MODE_JOIN before PAKE, but sent {bytes} bytes"
            ),
        }

        // Also send a real v8 SPAKE2 prelude frame and verify 0 bytes are returned.
        let (_, spake_x) = spake2::Spake2::<spake2::Ed25519Group>::start_a(
            &spake2::Password::new([0x42; 32]),
            &spake2::Identity::new(b"seam-join-initiator-v8"),
            &spake2::Identity::new(b"seam-join-owner-v8"),
        );
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut frame = Vec::with_capacity(1 + 2 + spake_x.len());
        frame.push(CONN_MODE_JOIN);
        frame.extend_from_slice(&(spake_x.len() as u16).to_be_bytes());
        frame.extend_from_slice(&spake_x);
        stream.write_all(&frame).await.unwrap();

        let mut resp = [0u8; 16];
        let n = tokio::time::timeout(Duration::from_secs(2), stream.read(&mut resp))
            .await
            .expect("non-owner should close immediately");
        match n {
            Ok(0) => {} // Clean EOF before PAKE
            Err(_) => {} // RST before PAKE
            Ok(bytes) => panic!(
                "non-owner must close CONN_MODE_JOIN before sending PAKE reply, but sent {bytes} bytes"
            ),
        }

        non_owner.shutdown();
    }

    #[test]
    fn advertised_join_tag_only_on_owner_also_while_joins_are_closed() {
        let ((_, _, mut non_owner_mem), (_, _, mut owner_mem)) = two_member_setup();
        assert!(advertised_join_tag(&owner_mem).is_some());

        // A closed Space stays findable, so that the owner can answer "closed" or "removed".
        owner_mem.space_state.allow_joins = false;
        assert!(advertised_join_tag(&owner_mem).is_some());

        non_owner_mem.join_code_tag_hex = Some("0123456789abcdef".into());
        non_owner_mem.space_state.allow_joins = true;
        assert!(advertised_join_tag(&non_owner_mem).is_none());
    }

    #[tokio::test]
    async fn unsolicited_and_duplicate_pong_are_ignored() {
        let ((host_a, id_a, mem_a), (host_b, id_b, mem_b)) = two_member_setup();
        let mut cfg_b = local_net_config(host_b.clone(), id_b, mem_b);
        // Long ping interval so only the initial t=0 ping is sent during the test.
        cfg_b.ping_interval = Duration::from_secs(30);
        let (node_b, _rx_b) = NetNode::start(cfg_b).await.unwrap();
        let addr_b = node_b.local_addr();

        // Manually perform an authenticated member Noise handshake + Hello from A to B.
        let stream = TcpStream::connect(addr_b).await.unwrap();
        let mut hs = noise_handshake_initiator(
            stream,
            CONN_MODE_MEMBER,
            id_a.noise_private(),
            &mem_a.member_psk,
        )
        .await
        .unwrap();
        hs.writer
            .write_message(&Message::Hello {
                version: PROTOCOL_VERSION,
                host: host_a.clone(),
                udp_port: 12345,
                udp_nonce: [7u8; 32],
                space_state: Some(mem_a.space_state.clone()),
            })
            .await
            .unwrap();
        assert!(matches!(
            hs.reader.read_message().await.unwrap(),
            Message::Hello { .. }
        ));

        // Read B's single real Ping and answer it legitimately with udp_rx_seen = true.
        let real_t = loop {
            match hs.reader.read_message().await.unwrap() {
                Message::Ping { t, .. } => break t,
                _ => continue,
            }
        };
        hs.writer
            .write_message(&Message::Pong {
                t: real_t,
                udp_rx_seen: true,
            })
            .await
            .unwrap();

        // Wait until B processes the legitimate Pong.
        let deadline = Instant::now() + Duration::from_secs(2);
        while node_b.peer_latency_ms(host_a.id).is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let baseline_rtt = node_b
            .peer_latency_ms(host_a.id)
            .expect("legitimate Pong must record RTT");
        assert!(
            node_b
                .shared
                .peers
                .read()
                .unwrap()
                .get(&host_a.id)
                .unwrap()
                .udp_tx
                .is_peer_udp_rx_seen(),
            "legitimate Pong must set peer_udp_rx_seen = true"
        );

        // Sleep 150ms, then flood forged Pong { t: 0, udp_rx_seen: false } AND replay real_t.
        tokio::time::sleep(Duration::from_millis(150)).await;
        for _ in 0..8 {
            hs.writer
                .write_message(&Message::Pong {
                    t: 0,
                    udp_rx_seen: false,
                })
                .await
                .unwrap();
        }
        hs.writer
            .write_message(&Message::Pong {
                t: real_t,
                udp_rx_seen: false,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let peer_udp_seen_after = node_b
            .shared
            .peers
            .read()
            .unwrap()
            .get(&host_a.id)
            .unwrap()
            .udp_tx
            .is_peer_udp_rx_seen();
        assert!(
            peer_udp_seen_after,
            "unsolicited/duplicate Pong must not poison peer_udp_rx_seen"
        );
        let rtt_after = node_b.peer_latency_ms(host_a.id).unwrap();
        assert!(
            (rtt_after - baseline_rtt).abs() < 0.001,
            "unsolicited/duplicate Pong must not poison ewma RTT (before={baseline_rtt}, after={rtt_after})"
        );

        node_b.shutdown();
    }

    #[tokio::test]
    async fn multi_address_peer_does_not_probe_alternates_while_connected() {
        let ((host_a, id_a, mem_a), (host_b, id_b, mem_b)) = two_member_setup();
        let mut cfg_a = local_net_config(host_a.clone(), id_a, mem_a);
        let mut cfg_b = local_net_config(host_b.clone(), id_b, mem_b);
        // Long ping interval so the active link goes silent past PATH_PROBE_DELAY (500ms).
        cfg_a.ping_interval = Duration::from_secs(30);
        cfg_b.ping_interval = Duration::from_secs(30);
        cfg_a.peer_timeout = Duration::from_secs(30);
        cfg_b.peer_timeout = Duration::from_secs(30);

        let (node_a, _rx_a) = NetNode::start(cfg_a).await.unwrap();
        let (node_b, _rx_b) = NetNode::start(cfg_b).await.unwrap();
        let real_b = node_b.local_addr();

        // Secondary address (e.g. second NIC) that counts any unexpected probe dials.
        let alt_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let alt_addr = alt_listener.local_addr().unwrap();
        let alt_dials = Arc::new(AtomicUsize::new(0));
        let alt_dials_bg = Arc::clone(&alt_dials);
        let alt_task = tokio::spawn(async move {
            while let Ok((stream, _)) = alt_listener.accept().await {
                alt_dials_bg.fetch_add(1, Ordering::Relaxed);
                drop(stream);
            }
        });

        assert_eq!(node_a.connect_manual_wait(real_b).await.unwrap(), host_b.id);

        // Seed both the active address and the secondary address as the peer's latest mDNS set.
        node_a
            .shared
            .discovered_addrs
            .lock()
            .unwrap()
            .insert(host_b.id, vec![real_b, alt_addr]);
        node_a
            .shared
            .latest_mdns_addrs
            .lock()
            .unwrap()
            .insert(host_b.id, vec![real_b, alt_addr]);
        ensure_peer_dialer_with_source(Arc::clone(&node_a.shared), host_b.id, false);

        // Wait well past PATH_PROBE_DELAY (500ms); a multi-homed peer whose active address is
        // still advertised must NOT be probed on its secondary address.
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert_eq!(
            alt_dials.load(Ordering::Relaxed),
            0,
            "connected multi-address peer must not dial alternate address while active addr is still advertised"
        );

        alt_task.abort();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn mdns_announcement_wakes_long_backoff_promptly() {
        let ((host_a, id_a, mem_a), (host_b, id_b, mem_b)) = two_member_setup();
        let (node_a, _rx_a) = NetNode::start(local_net_config(host_a, id_a, mem_a))
            .await
            .unwrap();

        // Bind a listener that accepts and immediately drops so each dial fails in ~1ms
        // (unlike an unbound loopback port on Windows, which waits 2s for SYN retries) and
        // backoff grows to >= 1s (100 + 200 + 400 + 800 = 1500ms -> sleeping in 1600ms backoff).
        let drop_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let drop_addr = drop_listener.local_addr().unwrap();
        let drop_task = tokio::spawn(async move {
            while let Ok((stream, _)) = drop_listener.accept().await {
                drop(stream);
            }
        });

        node_a
            .shared
            .discovered_addrs
            .lock()
            .unwrap()
            .insert(host_b.id, vec![drop_addr]);
        ensure_peer_dialer(Arc::clone(&node_a.shared), host_b.id);

        // Wait until dialer is sleeping in >= 1s backoff (~1.7s).
        tokio::time::sleep(Duration::from_millis(1700)).await;

        // Now bring peer B online and announce its address via an mDNS hint wake.
        let (node_b, _rx_b) = NetNode::start(local_net_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();
        let real_b = node_b.local_addr();
        let started = Instant::now();
        node_a
            .shared
            .discovered_addrs
            .lock()
            .unwrap()
            .insert(host_b.id, vec![real_b]);
        ensure_peer_dialer_with_source(Arc::clone(&node_a.shared), host_b.id, false);

        let deadline = Instant::now() + Duration::from_millis(500);
        while node_a.peer_sender(host_b.id).is_none() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            node_a.peer_sender(host_b.id).is_some(),
            "mDNS announcement during long backoff must reconnect promptly (waited {:?})",
            started.elapsed()
        );

        drop_task.abort();
        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn global_join_backoff_blocks_joins_without_blocking_member_reconnects() {
        // B is the owner: only the owner takes join connections at all.
        let ((host_a, id_a, mem_a), (host_b, id_b, mem_b)) = two_member_setup();
        let mut cfg_b = local_net_config(host_b.clone(), id_b, mem_b);
        cfg_b.ip_backoff = IpBackoffConfig {
            window: Duration::from_secs(60),
            threshold: 2,
            base_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(10),
        };
        let (node_b, _rx_b) = NetNode::start(cfg_b).await.unwrap();
        let addr_b = node_b.local_addr();

        // Engage global join backoff via 6 (= threshold * 3) failed joins from distinct non-loopback IPs.
        {
            let mut tracker = node_b.shared.ip_backoff.lock().unwrap();
            let now = Instant::now();
            for i in 1..=6u8 {
                let ip = IpAddr::V4(Ipv4Addr::new(198, 51, 100, i));
                tracker.record_join_failure(ip, now);
            }
        }

        // A brand-new join attempt from loopback (never seen before) must be rejected early by
        // global join backoff BEFORE reading or sending any PAKE bytes (SEAM-08-19).
        {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut raw = TcpStream::connect(addr_b).await.unwrap();
            raw.write_all(&[CONN_MODE_JOIN]).await.unwrap();
            let mut resp = [0u8; 16];
            let n = tokio::time::timeout(Duration::from_secs(1), raw.read(&mut resp))
                .await
                .expect("join backoff must close immediately after mode byte without waiting for PAKE");
            match n {
                Ok(0) | Err(_) => {}
                Ok(bytes) => panic!("join backoff must send 0 bytes before PAKE, sent {bytes}"),
            }
        }
        let joiner_id = NodeIdentity::generate();
        let joiner_host = HostInfo {
            id: uuid::Uuid::from_u128(0x9999),
            name: "Joiner".into(),
            os: Os::Windows,
            displays: Vec::new(),
        };
        let join_res = crate::membership::try_join_addr(
            addr_b,
            joiner_host,
            &joiner_id,
            &[0x42u8; 32],
        )
        .await;
        assert!(
            matches!(join_res, Err(crate::membership::JoinError::Other(_))),
            "global join backoff must reject CONN_MODE_JOIN before msg2; got {join_res:?}"
        );

        // Meanwhile, an authorized member (host_a) connecting over CONN_MODE_MEMBER on the same
        // loopback IP must NOT be blocked by global join backoff!
        let (node_a, _rx_a) = NetNode::start(local_net_config(host_a, id_a, mem_a))
            .await
            .unwrap();
        assert_eq!(node_a.connect_manual_wait(addr_b).await.unwrap(), host_b.id);

        node_b.shutdown();
        node_a.shutdown();
    }

    /// SEAM-08-23: a join attempt is counted when it starts. Counted only when it ended, every
    /// connection already in flight got a guess before the first failure was recorded.
    #[tokio::test]
    async fn join_attempt_is_counted_before_it_finishes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // B is the owner: only the owner takes join connections at all.
        let (_, (host_b, id_b, mem_b)) = two_member_setup();
        let mut cfg_b = local_net_config(host_b, id_b, mem_b);
        cfg_b.ip_backoff = IpBackoffConfig {
            window: Duration::from_secs(60),
            threshold: 1,
            base_backoff: Duration::from_secs(30),
            max_backoff: Duration::from_secs(30),
        };
        let (node_b, _rx_b) = NetNode::start(cfg_b).await.unwrap();
        let addr_b = node_b.local_addr();

        // The first attempt is let in and then stalls before its SPAKE2 message: it has not
        // failed yet, and the owner keeps waiting for it.
        let mut first = TcpStream::connect(addr_b).await.unwrap();
        first.write_all(&[CONN_MODE_JOIN]).await.unwrap();
        let mut buf = [0u8; 16];
        assert!(
            tokio::time::timeout(Duration::from_millis(400), first.read(&mut buf))
                .await
                .is_err(),
            "the owner must keep the first join attempt open while it waits for SPAKE2"
        );

        // A second attempt while the first is still in flight must already meet the limit.
        let mut second = TcpStream::connect(addr_b).await.unwrap();
        second.write_all(&[CONN_MODE_JOIN]).await.unwrap();
        let n = tokio::time::timeout(Duration::from_secs(1), second.read(&mut buf))
            .await
            .expect("a join attempt beyond the limit must be closed at once");
        match n {
            Ok(0) | Err(_) => {}
            Ok(bytes) => panic!("a refused join attempt must get no bytes, got {bytes}"),
        }

        drop(first);
        node_b.shutdown();
    }
}
