//! Rolling latency, inter-arrival jitter, gap counters, and benchmark report types.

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
        self.packets_rx += 1;
        if let Some(prev) = self.last_rx {
            let dt = now.saturating_duration_since(prev);
            if dt < BURST_IDLE_CUTOFF {
                let dt_us = dt.as_micros() as u64;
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

#[cfg(test)]
mod reporting_tests;
