//! Shorten only long held backlogs on slow injectors. Fast injectors keep beta.5 playout.
//! All times are local monotonic observations.
use seam_proto::{HostId, Motion};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) struct Room {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

// Fixed storage owned by the injection thread. One long system call
// cannot justify collapsing a queue, nor can a stale cost after idle.
#[derive(Default)]
pub(super) struct Calls {
    samples: [Option<(Instant, Duration)>; 9],
    cursor: usize,
}

impl Calls {
    pub(super) fn record(&mut self, completed: Instant, elapsed: Duration) {
        self.samples[self.cursor] = Some((completed, elapsed));
        self.cursor = (self.cursor + 1) % self.samples.len();
    }

    fn expensive(&self, now: Instant, waiting: usize, bound: Duration) -> bool {
        let mut costs = [Duration::ZERO; 9];
        let mut len = 0;
        for &(end, duration) in self.samples.iter().flatten() {
            if now.checked_duration_since(end).is_some_and(|age| age <= Duration::from_secs(5)) {
                costs[len] = duration;
                len += 1;
            }
        }
        if len < 5 {
            return false;
        }
        // Lower median for even windows. Require strictly more work than the bound.
        costs[..len].sort_unstable();
        costs[(len - 1) / 2].as_nanos() * waiting as u128 > bound.as_nanos()
    }
}

// Limit the frequency of jumps in a train of separate outages.
const MIN_SKIP_INTERVAL: Duration = Duration::from_secs(1);
const PROOF_LIFETIME: Duration = Duration::from_secs(3);
const DRAIN_LIMIT: Duration = Duration::from_millis(50);
const DRAIN_INTERVAL: Duration = Duration::from_millis(1);
const BUNCH: u64 = 6;
// Never credit a report with more than 1 ms. Faster mice can only
// shorten this value. Observe a clean window, not individual release
// spacings, and exclude the first 50 ms after any interruption.
const MAX_REPORT_NS: u64 = 1_000_000;
const RATE_WINDOW: Duration = Duration::from_millis(64);
const NORMAL_GAP: Duration = Duration::from_millis(10);

#[derive(Default)]
struct Cadence {
    window: Option<(Instant, u64)>,
    interrupted: Option<Instant>,
    packet: Duration,
    // Match the replay's eight idle peers. Never evict a faster rate.
    fast: Vec<(HostId, u64)>,
}

impl Cadence {
    fn interval(&self, host: HostId) -> u64 {
        let unknown = if self.fast.len() == 8 { 0 } else { MAX_REPORT_NS };
        self.fast.iter().find(|r| r.0 == host).map_or(unknown, |r| r.1)
    }

    fn observe(&mut self, host: HostId, at: Instant, dt: Duration, seq: u64) {
        if dt > NORMAL_GAP || dt < Duration::from_micros(100) {
            self.window = None;
            self.interrupted = Some(at);
            return;
        }
        if self.interrupted.is_some_and(|t| at.saturating_duration_since(t) <= DRAIN_LIMIT) {
            return;
        }
        self.packet = dt;
        let (first, start) = *self.window.get_or_insert((at, seq));
        let span = at.duration_since(first);
        if span >= RATE_WINDOW {
            let ns = (span.as_nanos() / u128::from(seq - start)) as u64;
            self.window = Some((at, seq));
            if ns < self.interval(host) {
                if let Some(r) = self.fast.iter_mut().find(|r| r.0 == host) {
                    r.1 = ns;
                } else {
                    self.fast.push((host, ns));
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Burst {
    at: Instant,
    first: u64,
    received: u64,
    period_ns: u64,
}

pub(super) struct Recovery {
    idle: bool,
    bound: Duration,
    last: Option<(HostId, Motion, Instant)>,
    cadence: Cadence,
    candidate: Option<Burst>,
    proof: Option<Instant>,
    pub(super) calls: Calls,
    spent: bool,
    after_edge: bool,
    last_skip: Option<Instant>,
}

impl Recovery {
    pub(super) fn new(bound: Duration) -> Self {
        Self {
            bound, idle: false, last: None, cadence: Cadence::default(), candidate: None, proof: None,
            calls: Calls::default(), spent: false, after_edge: false, last_skip: None,
        }
    }

    pub(super) fn keepalive(&mut self, host: HostId, at: Instant) {
        // A packet during a motion gap can disprove silence. Its absence
        // never proves anything (in particular on the TCP path).
        if self.last.is_some_and(|(peer, _, prev)| peer == host && at > prev) {
            self.idle = true;
            self.cadence.window = None;
        }
    }

    pub(super) fn arrival(&mut self, host: HostId, m: Motion, at: Instant) {
        if !ordinary(m) {
            self.barrier();
            return;
        }
        let previous = self.last.replace((host, m, at));
        let Some((peer, p, when)) = previous else { return };
        if host != peer || p.epoch != m.epoch || p.seq >= m.seq || when > at {
            self.barrier();
            self.last = Some((host, m, at));
            return;
        }
        let dt = at.duration_since(when);
        let rested = std::mem::take(&mut self.idle);
        self.cadence.observe(host, at, dt, m.seq);
        if dt >= self.bound {
            // Subtract the usual packet interval. A 199 ms outage at
            // 1 kHz can produce 200 ms between receipts.
            let packet = self.cadence.packet.max(Duration::from_millis(1));
            self.candidate = (!rested && dt.saturating_sub(packet) >= self.bound).then(|| Burst {
                at, first: m.seq, received: 1, period_ns: self.cadence.interval(host),
            });
            self.proof = None;
            self.spent = false;
            self.after_edge = false;
            return;
        }
        if let Some(b) = &mut self.candidate {
            // Tolerate imperfect spacing within the release. Six is a minimum,
            // not evidence that the sender was moving during a long silence.
            if at.duration_since(b.at) <= DRAIN_LIMIT {
                b.received += 1;
                let span = u128::from(m.seq - b.first + 1) * u128::from(b.period_ns);
                if b.received >= BUNCH && span >= self.bound.as_nanos() && self.proof.is_none() {
                    self.proof = Some(at);
                }
                return;
            }
            self.candidate = None;
        }
    }

    /// Advance through the actual queue tail without manufacturing a new gap.
    pub(super) fn consumed(&mut self, host: HostId, m: Motion, at: Instant) {
        self.cadence.window = None;
        self.cadence.interrupted = Some(at);
        if let Some((_, _, prev)) = self.last {
            if at < prev {
                self.barrier();
                return;
            }
        }
        self.last = Some((host, m, at));
    }

    pub(super) fn due(&self, oldest: Instant, now: Instant) -> bool {
        !self.spent
            && self.proof.and_then(|t| now.checked_duration_since(t)).is_some_and(|age| age <= PROOF_LIFETIME)
            && self.last.is_some_and(|(_, _, at)| at <= now)
            && oldest <= now
            && (self.after_edge || self.last_skip.is_none_or(|t| now.saturating_duration_since(t) >= MIN_SKIP_INTERVAL))
    }

    pub(super) fn queue_due(&self, now: Instant) -> bool {
        self.last.is_some_and(|(_, _, at)| self.due(at, now))
    }

    pub(super) fn committed(&mut self, now: Instant) {
        if !self.after_edge {
            self.last_skip = Some(now);
        }
        self.spent = true;
    }

    pub(super) fn ordered(&mut self) {
        self.after_edge = self.last_skip.zip(self.proof).is_some_and(|(skip, proof)| skip >= proof);
        self.spent = false;
    }

    /// Inspect only receipts already available. While the batch is
    /// incomplete, ordinary playback continues without a timer or wait.
    pub(super) fn stretch(
        &mut self,
        now: Instant,
        base: Motion,
        room: Room,
        held: impl Iterator<Item = Option<Motion>>,
        arrivals: impl Iterator<Item = Option<(Motion, Instant)>>,
    ) -> usize {
        let Some((_, _, mut last)) = self.last else { return 0 };
        let Some(proof) = self.proof else { return 0 };
        let mut closed = false;
        let mut invalid = false;
        let tail = arrivals.map_while(|item| {
            let Some((m, at)) = item else {
                closed = true;
                return None;
            };
            if at < last || at > now {
                invalid = true;
                return None;
            }
            if at.duration_since(last) >= DRAIN_INTERVAL || at.saturating_duration_since(proof) > DRAIN_LIMIT {
                closed = true;
                return None;
            }
            last = at;
            Some(Some(m))
        });
        let n = prefix(base, room, false, held.chain(tail));
        if invalid || n == 0 {
            return 0;
        }
        if !closed && now.saturating_duration_since(last) < DRAIN_INTERVAL
            && now.saturating_duration_since(proof) < DRAIN_LIMIT
        {
            return 0;
        }
        self.spent = true;
        if self.calls.expensive(now, n, self.bound) { n } else { 0 }
    }

    pub(super) fn barrier(&mut self) {
        let previous = self.last_skip;
        let calls = std::mem::take(&mut self.calls);
        let fast = std::mem::take(&mut self.cadence.fast);
        *self = Self::new(self.bound);
        self.cadence.fast = fast;
        self.calls = calls;
        self.last_skip = previous;
    }
}

fn ordinary(m: Motion) -> bool {
    m.epoch != 0 && m.seq != 0 && m.cum_dx.is_finite() && m.cum_dy.is_finite()
}

/// A barrier (None) ends the candidate. Check the original path and the
/// endpoint against the same single display, at normal speed. Reject any
/// edge contact, non-advancing sequence or change in displayed rounding.
pub(super) fn prefix(
    base: Motion,
    room: Room,
    held: bool,
    steps: impl IntoIterator<Item = Option<Motion>>,
) -> usize {
    let inside = |x: f64, y: f64| {
        x > 1.0 && y > 1.0 && x < room.width - 2.0 && y < room.height - 2.0
    };
    if held || !ordinary(base) || !inside(room.x, room.y) {
        return 0;
    }
    let (mut x, mut y) = (room.x, room.y);
    let mut prev = base;
    let mut count = 0;
    for step in steps {
        let Some(m) = step else { break };
        if !ordinary(m) || m.epoch != base.epoch || m.seq <= prev.seq {
            return 0;
        }
        let (dx, dy) = (m.cum_dx - prev.cum_dx, m.cum_dy - prev.cum_dy);
        x += dx;
        y += dy;
        if !inside(x, y) {
            return 0;
        }
        prev = m;
        count += 1;
    }
    if count < 2 || x.round() != (room.x + (prev.cum_dx - base.cum_dx)).round()
        || y.round() != (room.y + (prev.cum_dy - base.cum_dy)).round()
    {
        return 0;
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(seq: u64) -> Motion {
        Motion { epoch: 1, seq, cum_dx: seq as f64, cum_dy: 0.0 }
    }

    fn ready(gap_ms: u64, bound: u64) -> (Recovery, Instant) {
        let host = HostId::from_u128(1);
        let mut guard = Recovery::new(Duration::from_millis(bound));
        let t = Instant::now();
        for seq in 1..=10 {
            guard.arrival(host, m(seq), t + Duration::from_millis(seq));
        }
        let at = t + Duration::from_millis(11 + gap_ms);
        for i in 11..=310 {
            guard.arrival(host, m(i), at);
        }
        (guard, at)
    }

    const ROOM: Room = Room { x: 20.0, y: 20.0, width: 100.0, height: 100.0 };

    #[test]
    fn skip_receipt_burst_needs_no_added_delay_and_normal_reports_keep_the_evidence() {
        let (mut guard, at) = ready(1000, 200);
        let host = HostId::from_u128(1);
        for i in 1..=500 {
            guard.arrival(host, m(310 + i), at + Duration::from_millis(i));
        }
        assert!(guard.due(at, at + Duration::from_millis(500)));
        assert!(!guard.due(at, at + Duration::from_secs(30)));
    }

    #[test]
    fn skip_fractional_totals_and_turns_are_safe_only_in_the_interior() {
        let part = |i| Motion { cum_dx: i as f64 * 0.1, ..m(i) };
        assert_eq!(prefix(part(1), ROOM, false, (2..=500).map(|i| Some(part(i)))), 499);
        let back = Motion { cum_dx: 2.0, ..m(5) };
        assert_eq!(prefix(m(3), ROOM, false, [Some(m(4)), Some(back)]), 2);
        let edge = Motion { cum_dx: 85.0, ..m(4) };
        assert_eq!(prefix(m(3), ROOM, false, [Some(edge), Some(back)]), 0);
    }

    #[test]
    fn skip_spent_stretch_never_reopens_on_a_timer() {
        let (mut guard, at) = ready(1000, 200);
        guard.committed(at);
        for ms in [0, 1, 999, 1000, 2000] {
            assert!(!guard.due(at, at + Duration::from_millis(ms)));
        }
    }

    #[test]
    fn skip_measurement_needs_recent_repeated_slow_calls() {
        let mut calls = Calls::default();
        let now = Instant::now();
        let bound = Duration::from_millis(200);
        let fast = Duration::from_micros(20);
        let slow = Duration::from_micros(500);
        assert!(!calls.expensive(now, 1000, bound));
        for _ in 0..4 { calls.record(now, slow); }
        assert!(!calls.expensive(now, 1000, bound));
        calls.record(now, slow);
        assert!(!calls.expensive(now, 400, bound));
        assert!(calls.expensive(now, 401, bound));
        assert!(!calls.expensive(now + Duration::from_secs(6), 1000, bound));
        for _ in 0..5 { calls.record(now, fast); }
        assert!(!calls.expensive(now, 1000, bound));
        calls.record(now, Duration::from_secs(2));
        assert!(!calls.expensive(now, 1000, bound));
    }

    #[test]
    fn skip_same_burst_can_continue_after_an_ordered_edge() {
        let (mut guard, at) = ready(1000, 200);
        guard.committed(at);
        assert!(!guard.due(at, at + DRAIN_LIMIT));
        guard.ordered();
        guard.arrival(HostId::from_u128(1), m(311), at);
        assert!(guard.due(at, at));
        guard.barrier();
        assert!(!guard.due(at, at));
    }

    #[test]
    fn skip_hand_computed_endpoint_and_local_age() {
        let (guard, at) = ready(300, 200);
        assert!(guard.due(at, at));
        assert!(guard.due(at, at + Duration::from_millis(200)));
        // Three pixels in one straight step. Only 6 survives.
        assert_eq!(prefix(m(3), ROOM, false, (4..7).map(|i| Some(m(i)))), 3);
        assert_eq!(m(6).cum_dx - m(3).cum_dx, 3.0);
    }

    #[test]
    fn skip_stops_at_press_and_every_other_ordered_job() {
        let steps = [Some(m(4)), Some(m(5)), None, Some(m(6))];
        assert_eq!(prefix(m(3), ROOM, false, steps), 2);
        assert_eq!(prefix(m(3), ROOM, false, [Some(m(4)), None, Some(m(5))]), 0);
    }

    #[test]
    fn skip_rejects_drag_edge_epoch_duplicate_and_invalid_totals() {
        let steps = [Some(m(4)), Some(m(5))];
        assert_eq!(prefix(m(3), ROOM, true, steps), 0);
        assert_eq!(prefix(m(3), Room { x: 97.0, ..ROOM }, false, steps), 0);
        for bad in [m(4), m(2), Motion { epoch: 2, ..m(5) },
                    Motion { cum_dx: f64::NAN, ..m(5) }] {
            assert_eq!(prefix(m(3), ROOM, false, [Some(m(4)), Some(bad)]), 0);
        }
    }

    #[test]
    fn skip_needs_a_delivery_gap_not_only_a_slow_injector_or_a_rest() {
        for bound in [160, 200, 250] {
            for gap in [1, 54, 100, 130, 150, 159, 190, 199, 200, 201, 210, 250, 300, 1000, 2000] {
                let (guard, at) = ready(gap, bound);
                assert_eq!(guard.due(at, at + Duration::from_secs(2)), gap >= bound);
            }
        }
        let t = Instant::now();
        let host = HostId::from_u128(1);
        let mut guard = Recovery::new(Duration::from_millis(200));
        guard.arrival(host, m(1), t);
        for i in 2..10 {
            let at = t + Duration::from_millis(2000 + i);
            guard.arrival(host, m(i), at);
            assert!(!guard.due(at, at + Duration::from_secs(1)));
        }
        let (mut guard, at) = ready(1000, 200);
        assert!(!guard.due(at, at - Duration::from_secs(1)));
        guard.arrival(host, m(311), at - Duration::from_millis(1));
        assert!(!guard.due(at, at + Duration::from_secs(1)));
    }

    #[test]
    fn skip_strict_rate_and_keepalive_veto_short_restarts() {
        let host = HostId::from_u128(7);
        let start = Instant::now();
        for (lead, count) in [(10, 126), (1, 300)] {
            let mut s = Recovery::new(Duration::from_millis(200));
            for i in 1..=lead {
                s.arrival(host, m(i), start + Duration::from_millis(i * 8));
            }
            let at = start + Duration::from_secs(1);
            if count == 300 {
                s.keepalive(host, at - Duration::from_millis(120));
            }
            for i in 1..=count {
                s.arrival(host, m(lead+i), at);
            }
            assert!(!s.queue_due(at), "{lead}/{count}");
        }
    }

    #[test]
    fn skip_fast_source_stays_fast_across_rest_and_crossing_but_not_for_other_peers() {
        let mut s = Recovery::new(Duration::from_millis(200));
        let t = Instant::now();
        let fast = HostId::from_u128(1);
        for i in 1..=400 {
            s.arrival(fast, m(i), t + Duration::from_micros(i * 250));
        }
        for (peer, expected) in [(fast, false), (HostId::from_u128(2), true)] {
            s.barrier();
            for i in 1..=10 {
                s.arrival(peer, m(i), t + Duration::from_millis(200 + i * 8));
            }
            let at = t + Duration::from_secs(1);
            for i in 11..=310 {
                s.arrival(peer, m(i), at);
            }
            assert_eq!(s.queue_due(at), expected);
        }
    }

    #[test]
    fn skip_has_a_time_limit_even_across_barriers_and_trains_of_holes() {
        let (mut guard, at) = ready(1000, 200);
        let host = HostId::from_u128(1);
        let mut skips = Vec::new();
        for i in 0..10 {
            let arrival = at + Duration::from_millis(i * 300);
            let now = arrival + Duration::from_millis(200);
            if i > 0 {
                for j in 1..=300 {
                    guard.arrival(host, m(10 + 300 * i + j), arrival);
                }
            }
            if guard.due(arrival, now) {
                skips.push(i);
                guard.committed(now);
                guard.barrier();
                for j in 1..=10 {
                    guard.arrival(host, m(300 + i * 300 + j), arrival + Duration::from_millis(j));
                }
            }
        }
        assert_eq!(skips, [0, 4, 8]);
    }
}
