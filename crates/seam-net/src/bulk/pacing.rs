use std::time::{Duration, Instant};

use crate::PeerHandle;

/// Delay-based congestion control for one bulk TCP connection. The control socket's Pong RTT
/// is independent of bulk buffering and remains available when audio is the only active lane.
pub(super) struct BulkPacer {
    peer: Option<PeerHandle>,
    base_ms: Option<f64>,
    last_ms: Option<f64>,
    sample_at: Instant,
    bytes: u64,
    rate: Option<f64>,
    deadline: Instant,
}

impl BulkPacer {
    pub(super) fn new(peer: Option<PeerHandle>) -> Self {
        let now = Instant::now();
        Self {
            base_ms: peer.as_ref().and_then(PeerHandle::latency_ms),
            last_ms: None,
            peer,
            sample_at: now,
            bytes: 0,
            rate: None,
            deadline: now,
        }
    }

    fn observe(&mut self, rtt: f64, delivered: f64) {
        let base = self.base_ms.get_or_insert(rtt);
        // Age the minimum so a lasting path RTT shift cannot keep a healthy link throttled.
        *base = (*base + 0.08 * (rtt - *base)).min(rtt);
        let growing = self.last_ms.is_some_and(|last| rtt > last + 0.25);
        if rtt - *base > 2.0 && growing {
            self.rate = Some((delivered * 0.65).max(128.0 * 1024.0));
        } else if rtt - *base <= 2.0 {
            if let Some(rate) = &mut self.rate {
                *rate = (*rate * 1.35).min(2e9);
            }
        }
        self.last_ms = Some(rtt);
    }

    pub(super) fn next_write(&mut self, bytes: usize, interactive: bool) -> Option<Instant> {
        let now = Instant::now();
        let elapsed = now.duration_since(self.sample_at);
        if interactive && self.rate.is_none() {
            self.rate = Some(8.0 * 1024.0 * 1024.0);
        }
        if elapsed >= Duration::from_millis(250) {
            if let Some(rtt) = self.peer.as_ref().and_then(PeerHandle::latency_ms) {
                self.observe(rtt, self.bytes as f64 / elapsed.as_secs_f64());
            }
            self.bytes = 0;
            self.sample_at = now;
        }
        self.bytes += bytes as u64;
        if let Some(rate) = self.rate {
            // Accumulate sub-timer intervals. Charge encryption and socket time against the
            // deadline and bound catch-up bursts after a stalled read.
            self.deadline = self.deadline.max(now - Duration::from_millis(1))
                + Duration::from_secs_f64(bytes as f64 / rate);
            if self.deadline.saturating_duration_since(now) >= Duration::from_millis(1) {
                return Some(self.deadline);
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_backs_off_on_queue_growth_and_recovers_on_stable_rtt() {
        let mut pacer = BulkPacer::new(None);
        pacer.observe(3.0, 20e6);
        assert!(pacer.rate.is_none());
        pacer.observe(9.0, 20e6);
        let reduced = pacer.rate.unwrap();
        assert!(reduced < 20e6);
        pacer.observe(9.0, reduced);
        assert_eq!(pacer.rate, Some(reduced));
        for _ in 0..32 {
            pacer.observe(9.0, reduced);
        }
        assert!(pacer.rate.unwrap() > 20e6);
    }
}
