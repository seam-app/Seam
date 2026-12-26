//! Rolling latency, inter-arrival jitter, gap counters, and benchmark report types.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use seam_proto::HostId;
use serde::{Deserialize, Serialize};

/// Number of recent microsecond samples retained per rolling recorder.
const RING_CAPACITY: usize = 2048;

/// Maximum gap between consecutive motion datagrams considered part of the same continuous
/// pointer-movement burst (longer pauses represent the user stopping the mouse, not lag).
const BURST_IDLE_CUTOFF: Duration = Duration::from_millis(100);

/// Minimum interval between `> 8 ms` gap warnings to avoid flooding logs on noisy Wi-Fi.
const WARN_8MS_COOLDOWN: Duration = Duration::from_secs(1);

/// Percentile summary of a latency/jitter sample set (values in microseconds).
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LatencySummary {
    pub samples: u64,
    pub p50_us: f64,
    pub p99_us: f64,
    pub max_us: f64,
}

impl LatencySummary {
    /// Compute p50, p99, and max (in µs) from a slice of microsecond samples.
    pub fn from_samples(samples: &[u64]) -> Self {
        if samples.is_empty() {
            return Self::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let p50 = sorted[n / 2] as f64;
        let p99 = sorted[((n - 1) * 99) / 100] as f64;
        let max = sorted[n - 1] as f64;
        Self {
            samples: n as u64,
            p50_us: p50,
            p99_us: p99,
            max_us: max,
        }
    }
}

/// Fixed-capacity ring buffer of microsecond samples (zero allocations on `record`).
#[derive(Debug, Clone)]
pub struct RingRecorder {
    buf: Vec<u64>,
    head: usize,
    total_count: u64,
}

impl Default for RingRecorder {
    fn default() -> Self {
        Self::new(RING_CAPACITY)
    }
}

impl RingRecorder {
    pub fn new(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity.max(1)),
            head: 0,
            total_count: 0,
        }
    }

    #[inline]
    pub fn record_us(&mut self, us: u64) {
        self.total_count += 1;
        if self.buf.len() < self.buf.capacity() {
            self.buf.push(us);
        } else {
            self.buf[self.head] = us;
            self.head = (self.head + 1) % self.buf.capacity();
        }
    }

    pub fn summary(&self) -> LatencySummary {
        let mut s = LatencySummary::from_samples(&self.buf);
        s.samples = self.total_count;
        s
    }
}

/// Receiver-side Motion datagram inter-arrival jitter and gap diagnostics for one peer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MotionStatsSnapshot {
    pub packets_rx: u64,
    pub jitter: LatencySummary,
    pub gaps_over_8ms: u64,
    pub gaps_over_16ms: u64,
}

/// Live tracker for incoming Motion datagram inter-arrival jitter and lag spikes (`> 8 ms` /
/// `> 16 ms`) on a single peer link.
#[derive(Debug)]
pub struct MotionJitterTracker {
    packets_rx: u64,
    last_rx: Option<Instant>,
    last_dt_us: Option<u64>,
    jitter: RingRecorder,
    gaps_over_8ms: u64,
    gaps_over_16ms: u64,
    last_8ms_warn: Option<Instant>,
}

impl Default for MotionJitterTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl MotionJitterTracker {
    pub fn new() -> Self {
        Self {
            packets_rx: 0,
            last_rx: None,
            last_dt_us: None,
            jitter: RingRecorder::default(),
            gaps_over_8ms: 0,
            gaps_over_16ms: 0,
            last_8ms_warn: None,
        }
    }

    /// Record the arrival time of a validated `Motion` datagram from `peer_id`.
    pub fn record(&mut self, now: Instant, peer_id: HostId) {
        let _ = self.record_and_gap(now, peer_id);
    }

    /// Record the arrival time of a validated `Motion` datagram from `peer_id` and return the
    /// within-burst inter-arrival gap in microseconds (`< 100 ms`), if any.
    pub fn record_and_gap(&mut self, now: Instant, peer_id: HostId) -> Option<u64> {
        self.packets_rx += 1;
        let mut gap_us = None;
        if let Some(prev) = self.last_rx {
            let dt = now.saturating_duration_since(prev);
            if dt < BURST_IDLE_CUTOFF {
                let dt_us = dt.as_micros() as u64;
                gap_us = Some(dt_us);
                if let Some(prev_dt) = self.last_dt_us {
                    let jitter_us = dt_us.abs_diff(prev_dt);
                    self.jitter.record_us(jitter_us);
                }
                self.last_dt_us = Some(dt_us);

                if dt_us > 16_000 {
                    self.gaps_over_16ms += 1;
                    self.gaps_over_8ms += 1;
                    tracing::warn!(
                        peer = %peer_id,
                        gap_ms = format_args!("{:.2}", dt_us as f64 / 1000.0),
                        gaps_16ms = self.gaps_over_16ms,
                        "motion datagram gap > 16 ms detected"
                    );
                } else if dt_us > 8_000 {
                    self.gaps_over_8ms += 1;
                    let should_warn = self
                        .last_8ms_warn
                        .is_none_or(|t| now.saturating_duration_since(t) >= WARN_8MS_COOLDOWN);
                    if should_warn {
                        self.last_8ms_warn = Some(now);
                        tracing::warn!(
                            peer = %peer_id,
                            gap_ms = format_args!("{:.2}", dt_us as f64 / 1000.0),
                            gaps_8ms = self.gaps_over_8ms,
                            "motion datagram gap > 8 ms detected"
                        );
                    }
                }
            } else {
                // New movement burst after user paused moving the pointer.
                self.last_dt_us = None;
            }
        }
        self.last_rx = Some(now);
        gap_us
    }

    pub fn snapshot(&self) -> MotionStatsSnapshot {
        MotionStatsSnapshot {
            packets_rx: self.packets_rx,
            jitter: self.jitter.summary(),
            gaps_over_8ms: self.gaps_over_8ms,
            gaps_over_16ms: self.gaps_over_16ms,
        }
    }
}

/// Live per-peer path quality summary exposed in `Engine::snapshot()` (`peers[].link`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLinkQuality {
    /// Smoothed round-trip time in milliseconds, or `None` before the first sample.
    pub rtt_ms: Option<f64>,
    /// Smoothed inter-sample RTT jitter in milliseconds, or `None` before two samples.
    pub jitter_ms: Option<f64>,
    /// Rolling UDP packet loss percentage (`0.0..=100.0`).
    pub loss_pct: f64,
    /// Active motion transport: `"udp"`, `"tcp-fallback"`, or `"connecting"`.
    pub transport: String,
}

/// Rolling UDP packet loss estimator driven by monotonic input-lane sequence numbers.
///
/// Resets its rolling window periodically so transient Wi-Fi drops do not pin `loss_pct` forever,
/// and handles out-of-order arrivals within the replay window without over-counting loss.
#[derive(Debug)]
pub(crate) struct PacketLossTracker {
    window_start: Instant,
    max_seq: u64,
    first_seq: u64,
    received: u64,
    prev_loss_pct: f64,
}

impl Default for PacketLossTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl PacketLossTracker {
    const WINDOW_DURATION: Duration = Duration::from_secs(5);

    pub fn new() -> Self {
        Self {
            window_start: Instant::now(),
            max_seq: 0,
            first_seq: 0,
            received: 0,
            prev_loss_pct: 0.0,
        }
    }

    /// Record an authenticated UDP packet with monotonic `seq >= 1`.
    pub fn record(&mut self, seq: u64, now: Instant) {
        if seq == 0 {
            return;
        }
        if self.first_seq == 0 {
            // Each end installs its receive session independently. Earlier keepalives may
            // predate this receive session and cannot establish a loss measurement.
            self.first_seq = seq;
            self.window_start = now;
        } else if now.saturating_duration_since(self.window_start) >= Self::WINDOW_DURATION {
            self.prev_loss_pct = self.current_window_loss_pct();
            self.first_seq = self.max_seq + 1;
            self.received = 0;
            self.window_start = now;
        }
        if seq >= self.first_seq {
            self.max_seq = self.max_seq.max(seq);
            self.received += 1;
        }
    }

    fn current_window_loss_pct(&self) -> f64 {
        if self.received == 0 {
            return self.prev_loss_pct;
        }
        let expected = self.max_seq - self.first_seq + 1;
        (expected - self.received) as f64 * 100.0 / expected as f64
    }

    /// Current rolling loss percentage (`0.0..=100.0`), rounded to 2 decimal places.
    pub fn loss_pct(&self) -> f64 {
        (self.current_window_loss_pct() * 100.0).round() / 100.0
    }
}

/// RFC 3550-style smoothed RTT jitter estimator (`J = J + (|D| - J) / 16`) in microseconds.
#[derive(Debug, Default)]
pub(crate) struct RttJitterTracker {
    last_rtt_us: Option<u64>,
    jitter_us: Option<f64>,
}

impl RttJitterTracker {
    pub fn record_rtt_us(&mut self, rtt_us: u64) {
        if let Some(prev) = self.last_rtt_us {
            let d = rtt_us.abs_diff(prev) as f64;
            let next = match self.jitter_us {
                Some(j) => j + (d - j) / 16.0,
                None => d,
            };
            self.jitter_us = Some(next);
        }
        self.last_rtt_us = Some(rtt_us);
    }

    pub fn jitter_ms(&self) -> Option<f64> {
        self.jitter_us.map(|us| ((us / 1000.0) * 10.0).round() / 10.0)
    }
}

/// Network-layer diagnostic summary for one connected peer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerNetDiagnostics {
    pub host_id: HostId,
    pub udp_active: bool,
    pub udp_fallback: bool,
    pub rtt: LatencySummary,
    pub motion: MotionStatsSnapshot,
    #[serde(default)]
    pub loss_pct: f64,
    #[serde(default)]
    pub jitter_ms: Option<f64>,
}

/// Result of an active peer latency/jitter benchmark (`seam-cli bench --peer <name>`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchReport {
    pub peer_id: HostId,
    pub peer_name: String,
    pub transport: String,
    pub duration_ms: u64,
    pub sent: u64,
    pub received: u64,
    pub loss_pct: f64,
    pub rtt: LatencySummary,
    pub inter_arrival_jitter: LatencySummary,
    pub gaps_over_8ms: u64,
    pub gaps_over_16ms: u64,
    #[serde(default)]
    pub tx_packets_per_sec: f64,
    #[serde(default)]
    pub tx_bytes_per_sec: f64,
    #[serde(default)]
    pub rx_packets_per_sec: f64,
    #[serde(default)]
    pub rx_bytes_per_sec: f64,
}

/// Process-wide loop health plus one numeric snapshot per connected peer, drained once a second
/// for the always-on link diagnostics log. Contains no names, addresses or keys.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkTelemetry {
    /// Longest overshoot of a timed `seam-udp-tx` sleep since the previous drain: how much later
    /// than requested the send loop woke. A stalled or throttled process shows up here.
    pub udp_tx_late_max_us: u64,
    // Timeout peaks by winning deadline, and startup policy on the send thread.
    pub udp_pace_late_us: u64,
    pub udp_keepalive_late_us: u64,
    pub udp_qos_result: i32,
    pub udp_qos_class: u64,
    pub udp_latency_policy: u64,
    pub udp_pace_slice_us: u64,
    /// Longest time `seam-udp-rx` spent handling one datagram (decrypt, callbacks, locks) since
    /// the previous drain. While it is busy, later datagrams wait in the socket buffer.
    pub udp_rx_busy_max_us: u64,
    pub peers: Vec<PeerLinkTelemetrySnapshot>,
}

/// Per-peer numeric link telemetry drained once per second for always-on diagnostics.
/// `*_total` fields are cumulative for the connection; the others cover the time since the
/// previous drain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerLinkTelemetrySnapshot {
    /// Opaque in-memory context for the link writer. Never serialized.
    pub endpoints: crate::path::Endpoints,
    pub gauges: crate::gauges::Sample,
    pub host_id: HostId,
    pub conn_id: u64,
    /// Motion transport: `0` = not confirmed yet, `1` = UDP, `2` = TCP fallback.
    pub transport: u8,
    /// Number of TCP `Pong` round-trip samples.
    pub rtt_samples: u64,
    /// Minimum round trip in microseconds (`0` when `rtt_samples == 0`).
    pub rtt_min_us: u64,
    pub rtt_sum_us: u64,
    /// Maximum round trip in microseconds (`0` when `rtt_samples == 0`).
    pub rtt_max_us: u64,
    /// Packets sent (UDP datagrams + TCP control messages).
    pub tx_packets_total: u64,
    /// Packets received (UDP datagrams + TCP control messages).
    pub rx_packets_total: u64,
    /// UDP datagrams missing on receive (sequence gaps, input + audio lanes).
    pub udp_lost_packets_total: u64,
    /// Local outbound drops: audio past its deadline or queue limit, socket send errors, full
    /// TCP queues.
    pub tx_drops_total: u64,
    /// Longest gap between received motion packets inside one burst (`< 100 ms`).
    pub motion_gap_max_us: u64,
    /// Number of UDP keepalives used for the one-way delay offsets below.
    pub keepalive_samples: u64,
    /// Smallest and largest `local receive time - sender send time` of UDP keepalives, both
    /// measured from each side's connection start. The two clocks start a few milliseconds apart
    /// and drift slowly, so only changes of this offset are meaningful (`0` without samples).
    pub keepalive_offset_min_us: i64,
    pub keepalive_offset_max_us: i64,
    /// Longest overshoot of the `seam-net-io` heartbeat timer.
    pub net_wake_late_max_us: u64,
    /// Longest wait of a motion sample or audio frame in the UDP send queue (motion includes its
    /// deliberate pacing hold of up to 3 ms).
    pub udp_queue_max_us: u64,
    /// Longest wait of a message in the outgoing TCP control queues.
    pub tcp_queue_max_us: u64,
    /// Longest TCP control write (encrypt + socket write + flush). Grows when the socket buffer
    /// is full, that is when the network or the peer is not taking data.
    pub tcp_write_max_us: u64,
    /// UDP input-lane wire bytes sent.
    pub tx_input_bytes_total: u64,
    /// UDP audio-lane wire bytes sent.
    pub tx_audio_bytes_total: u64,
    /// TCP control wire bytes sent.
    pub tx_ctrl_bytes_total: u64,
    /// UDP wire bytes received (input + audio lanes).
    pub rx_udp_bytes_total: u64,
    /// UDP audio-lane wire bytes received.
    pub rx_audio_bytes_total: u64,
    /// The heartbeats and keepalives of this interval one by one, with their times.
    pub delay_samples: DelaySamples,
}

/// One timed delay measurement of a link, taken from traffic that flows anyway: a TCP heartbeat
/// (four a second) or a UDP keepalive (ten a second while nothing else is sent).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DelaySample {
    /// Microseconds on this process's monotonic clock: when the heartbeat was sent, or when
    /// the keepalive arrived.
    pub at_us: u64,
    /// The heartbeat's round trip; for a keepalive, the receive time minus the sender's send
    /// time on its own clock, which is the one-way delay plus a constant.
    pub delay_us: i64,
    pub keepalive: bool,
}

/// The delay samples of one drain interval. Fixed size, so the telemetry snapshot stays `Copy`
/// and recording never allocates; samples beyond the capacity are dropped.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DelaySamples {
    len: u8,
    items: [DelaySample; Self::CAPACITY],
}

impl DelaySamples {
    /// Four heartbeats and ten keepalives a second, and a little room.
    pub const CAPACITY: usize = 20;

    pub fn push(&mut self, sample: DelaySample) {
        if let Some(slot) = self.items.get_mut(self.len as usize) {
            *slot = sample;
            self.len += 1;
        }
    }

    pub fn as_slice(&self) -> &[DelaySample] {
        &self.items[..self.len as usize]
    }
}

/// Microseconds since the first call in this process: the clock of every [`DelaySample`].
pub fn delay_clock_us(at: Instant) -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    at.saturating_duration_since(*START.get_or_init(|| at)).as_micros() as u64
}

#[derive(Debug, Default)]
struct RttWindow {
    samples: u64,
    min_us: u64,
    sum_us: u64,
    max_us: u64,
}

impl RttWindow {
    fn record(&mut self, rtt_us: u64) {
        if self.samples == 0 {
            self.min_us = rtt_us;
            self.max_us = rtt_us;
        } else {
            self.min_us = self.min_us.min(rtt_us);
            self.max_us = self.max_us.max(rtt_us);
        }
        self.samples += 1;
        self.sum_us = self.sum_us.saturating_add(rtt_us);
    }

    fn take(&mut self) -> (u64, u64, u64, u64) {
        let out = (self.samples, self.min_us, self.sum_us, self.max_us);
        *self = Self::default();
        out
    }
}

/// Peaks drained from [`PeerLinkMetrics`] once a second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PeerLinkPeaks {
    pub motion_gap_max_us: u64,
    pub keepalive_samples: u64,
    pub keepalive_offset_min_us: i64,
    pub keepalive_offset_max_us: i64,
    pub net_wake_late_max_us: u64,
    pub udp_queue_max_us: u64,
    pub tcp_queue_max_us: u64,
    pub tcp_write_max_us: u64,
}

/// Counters of one peer link. Hot paths only touch relaxed atomics; the RTT window lock is taken
/// four times a second by the heartbeat reader and once a second by the drain.
#[derive(Debug)]
pub(crate) struct PeerLinkMetrics {
    pub(crate) gauges: std::sync::Arc<crate::gauges::Gauges>,
    rtt_window: Mutex<RttWindow>,
    delay_samples: Mutex<DelaySamples>,
    tcp_tx_packets: AtomicU64,
    tcp_rx_packets: AtomicU64,
    tcp_tx_bytes: AtomicU64,
    tx_drops: AtomicU64,
    motion_gap_max_us: AtomicU64,
    keepalive_samples: AtomicU64,
    keepalive_offset_min_us: AtomicI64,
    keepalive_offset_max_us: AtomicI64,
    net_wake_late_max_us: AtomicU64,
    udp_queue_max_us: AtomicU64,
    tcp_queue_max_us: AtomicU64,
    tcp_write_max_us: AtomicU64,
}

impl Default for PeerLinkMetrics {
    fn default() -> Self {
        Self {
            gauges: Default::default(),
            rtt_window: Mutex::default(),
            delay_samples: Mutex::default(),
            tcp_tx_packets: AtomicU64::new(0),
            tcp_rx_packets: AtomicU64::new(0),
            tcp_tx_bytes: AtomicU64::new(0),
            tx_drops: AtomicU64::new(0),
            motion_gap_max_us: AtomicU64::new(0),
            keepalive_samples: AtomicU64::new(0),
            keepalive_offset_min_us: AtomicI64::new(i64::MAX),
            keepalive_offset_max_us: AtomicI64::new(i64::MIN),
            net_wake_late_max_us: AtomicU64::new(0),
            udp_queue_max_us: AtomicU64::new(0),
            tcp_queue_max_us: AtomicU64::new(0),
            tcp_write_max_us: AtomicU64::new(0),
        }
    }
}

impl PeerLinkMetrics {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn record_rtt_us(&self, rtt_us: u64) {
        self.rtt_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .record(rtt_us);
    }

    pub(crate) fn take_rtt_window(&self) -> (u64, u64, u64, u64) {
        self.rtt_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    /// Keep one timed delay measurement for the next drain. Never waits: the UDP receive
    /// thread calls this, and a sample that meets the drain is dropped.
    #[inline]
    pub(crate) fn record_delay_sample(&self, at: Instant, delay_us: i64, keepalive: bool) {
        if let Ok(mut samples) = self.delay_samples.try_lock() {
            samples.push(DelaySample {
                at_us: delay_clock_us(at),
                delay_us,
                keepalive,
            });
        }
    }

    pub(crate) fn take_delay_samples(&self) -> DelaySamples {
        std::mem::take(&mut *self.delay_samples.lock().unwrap_or_else(|e| e.into_inner()))
    }

    #[inline]
    pub(crate) fn record_tcp_tx(&self, wire_bytes: u64) {
        self.tcp_tx_packets.fetch_add(1, Ordering::Relaxed);
        self.tcp_tx_bytes.fetch_add(wire_bytes, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_tcp_rx(&self) {
        self.tcp_rx_packets.fetch_add(1, Ordering::Relaxed);
    }

    /// Control-stream messages received on this link so far.
    #[inline]
    pub(crate) fn tcp_rx_count(&self) -> u64 {
        self.tcp_rx_packets.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn record_tx_drop(&self) {
        self.tx_drops.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_motion_gap_us(&self, gap_us: u64) {
        self.motion_gap_max_us.fetch_max(gap_us, Ordering::Relaxed);
    }

    /// `offset_us` is the receiver's connection clock minus the sender's at send time.
    #[inline]
    pub(crate) fn record_keepalive_offset_us(&self, offset_us: i64) {
        self.keepalive_samples.fetch_add(1, Ordering::Relaxed);
        self.keepalive_offset_min_us
            .fetch_min(offset_us, Ordering::Relaxed);
        self.keepalive_offset_max_us
            .fetch_max(offset_us, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_net_wake_late_us(&self, late_us: u64) {
        self.net_wake_late_max_us
            .fetch_max(late_us, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_udp_queue_wait_us(&self, wait_us: u64) {
        self.udp_queue_max_us.fetch_max(wait_us, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_tcp_queue_wait_us(&self, wait_us: u64) {
        self.tcp_queue_max_us.fetch_max(wait_us, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_tcp_write_us(&self, write_us: u64) {
        self.tcp_write_max_us.fetch_max(write_us, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn tcp_counters(&self) -> (u64, u64, u64) {
        (
            self.tcp_tx_packets.load(Ordering::Relaxed),
            self.tcp_rx_packets.load(Ordering::Relaxed),
            self.tcp_tx_bytes.load(Ordering::Relaxed),
        )
    }

    #[inline]
    pub(crate) fn tx_drops_total(&self) -> u64 {
        self.tx_drops.load(Ordering::Relaxed)
    }

    /// Read and reset every per-interval peak. A sample recorded while this runs lands in this
    /// interval or the next one; the keepalive columns can then be off by one sample.
    pub(crate) fn take_peaks(&self) -> PeerLinkPeaks {
        let keepalive_samples = self.keepalive_samples.swap(0, Ordering::Relaxed);
        let offset_min = self.keepalive_offset_min_us.swap(i64::MAX, Ordering::Relaxed);
        let offset_max = self.keepalive_offset_max_us.swap(i64::MIN, Ordering::Relaxed);
        let has_offsets = offset_min <= offset_max;
        PeerLinkPeaks {
            motion_gap_max_us: self.motion_gap_max_us.swap(0, Ordering::Relaxed),
            keepalive_samples: if has_offsets { keepalive_samples } else { 0 },
            keepalive_offset_min_us: if has_offsets { offset_min } else { 0 },
            keepalive_offset_max_us: if has_offsets { offset_max } else { 0 },
            net_wake_late_max_us: self.net_wake_late_max_us.swap(0, Ordering::Relaxed),
            udp_queue_max_us: self.udp_queue_max_us.swap(0, Ordering::Relaxed),
            tcp_queue_max_us: self.tcp_queue_max_us.swap(0, Ordering::Relaxed),
            tcp_write_max_us: self.tcp_write_max_us.swap(0, Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod reporting_tests;
