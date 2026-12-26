//! Admission control for ordinary fallback motion, owned by one TCP writer.
//! All times are absolute virtual microseconds. No event or explicit carry
//! passes through the replaceable slot. A write already selected must finish.

use seam_proto::Motion;
use std::collections::VecDeque;

// A cold start with no hint must sustain 300 ms RTT plus a paired ACK.
// After observing a path, only ACKs advance the rolling window.
const STARTUP_US: u64 = 310_000;
const MAX_AGE_US: u64 = 320_000;
const WINDOW_US: u64 = 2_000_000;
const MAX_BYTES: usize = 3072;
const MAX_RECORD: usize = 56;
const FEW_BYTES: usize = 3 * 38;
const RECHECK_US: u64 = 2_000;

#[derive(Debug)]
struct InFlight {
    end: u64,
    sent_us: u64,
    bytes: usize,
}

/// A rolling minimum over observations, never an average of queueing delays.
#[derive(Default, Debug)]
pub struct MotionGate {
    latest: Option<Motion>,
    checkpoint: Option<(u64, u64)>,
    tracking: bool,
    committed: u64,
    motions: VecDeque<InFlight>,
    bytes: usize,
    minima: VecDeque<(u64, u64)>,
    hint: Option<u64>,
    last_ack: Option<u64>,
    observed_us: u64,
    slow_since: Option<u64>,
    slow_confirmed: bool,
}

impl MotionGate {
    /// Only the first feedback on a cold connection needs a hint. Once a
    /// complete motion is acknowledged even a pessimistic hint is discarded.
    pub fn rtt_hint(&mut self, us: u64) {
        if us != 0 && self.minima.is_empty() {
            self.hint = Some(us.min(STARTUP_US));
        }
    }

    fn observe(&mut self, sent_us: u64, now_us: u64) {
        // Advance only on ACKs. A rest (or an isolated long absence) is not
        // evidence that the old path minimum has become obsolete.
        let age = now_us.saturating_sub(sent_us);
        if let Some(last) = self.last_ack.replace(now_us) {
            let gap = now_us.saturating_sub(last);
            if gap <= MAX_AGE_US {
                self.observed_us += gap;
            } else if age <= MAX_AGE_US {
                // A fresh record after a rest was already in flight for one
                // round trip. Include that observation, excluding idle time.
                self.observed_us += age;
            }
        }
        while self
            .minima
            .front()
            .is_some_and(|&(at, _)| self.observed_us - at >= WINDOW_US)
        {
            self.minima.pop_front();
        }
        while self.minima.back().is_some_and(|&(_, old)| old >= age) {
            self.minima.pop_back();
        }
        self.minima.push_back((self.observed_us, age));

        // One compressed burst can be entirely older than the supported
        // clean range. Require a fresh, independent round trip for bypass.
        if age > MAX_AGE_US {
            let start = self.slow_since.get_or_insert(now_us);
            self.slow_confirmed |= sent_us >= *start;
        } else {
            self.slow_since = None;
            self.slow_confirmed = false;
        }
    }

    /// Replace only an unsent total. A checkpoint may have been committed
    /// while this sample was still in the producer's slot.
    pub fn offer(&mut self, motion: Motion, _now_us: u64) {
        if self
            .checkpoint
            .is_some_and(|(epoch, seq)| motion.epoch == epoch && motion.seq <= seq)
        {
            return;
        }
        if self
            .latest
            .is_none_or(|m| m.epoch != motion.epoch || m.seq < motion.seq)
        {
            self.latest = Some(motion)
        }
    }

    /// After a successful reliable input write, retire only covered totals.
    pub fn checkpoint(&mut self, m: Motion) {
        let seq = match self.checkpoint {
            Some((e, s)) if e == m.epoch => s.max(m.seq),
            _ => m.seq,
        };
        self.checkpoint = Some((m.epoch, seq));
        if self
            .latest
            .is_some_and(|p| p.epoch == m.epoch && p.seq <= seq)
        {
            self.latest = None
        }
    }

    /// Sample the stream tail before calling next. None restores immediate
    /// delivery while retaining the final unsent total. Bytes older than the
    /// first tracked write are harmless because TCP retires them first.
    pub fn outstanding(&mut self, bytes: impl Into<Option<usize>>, now_us: u64) {
        let Some(bytes) = bytes.into() else {
            self.tracking = false;
            self.committed = 0;
            self.motions.clear();
            self.bytes = 0;
            return;
        };
        self.tracking = true;
        let acknowledged = self.committed.saturating_sub(bytes as u64);
        while self.motions.front().is_some_and(|m| m.end <= acknowledged) {
            let m = self.motions.pop_front().unwrap();
            self.bytes -= m.bytes;
            self.observe(m.sent_us, now_us);
        }
    }

    /// Commit the encrypted wire length after a successful ordinary motion write.
    pub fn sent(&mut self, bytes: usize, now_us: u64) {
        if !self.tracking || bytes == 0 {
            return;
        }
        self.committed += bytes as u64;
        self.bytes += bytes;
        self.motions.push_back(InFlight {
            end: self.committed,
            sent_us: now_us,
            bytes,
        });
    }
    /// All other writes advance the same TCP offset but consume no motion budget.
    pub fn sent_other(&mut self, bytes: usize) {
        if self.tracking {
            self.committed += bytes as u64
        }
    }

    pub fn age_limit(&self, _now_us: u64) -> u64 {
        let Some(age) = self.minima.front().map(|&(_, age)| age).or(self.hint) else {
            return STARTUP_US;
        };
        if age > MAX_AGE_US {
            return 52_000;
        }
        // A paired ACK can wait for the second record. Use their actual
        // spacing, so a 1 kHz link keeps its two-millisecond margin.
        let spacing = self
            .motions
            .front()
            .zip(self.motions.get(1))
            .map_or(0, |(a, b)| b.sent_us.saturating_sub(a.sent_us));
        (age + spacing.clamp(2_000, 8_000)).min(MAX_AGE_US)
    }

    fn held(&self, now_us: u64) -> bool {
        if self.slow_confirmed
            && self
                .minima
                .front()
                .is_some_and(|&(_, age)| age > MAX_AGE_US)
        {
            return false;
        }
        let limit = self.age_limit(now_us);
        let budget = MAX_BYTES.max(limit.div_ceil(1_000) as usize * MAX_RECORD);
        if self.bytes > budget - MAX_RECORD {
            return true;
        }
        if self.motions.len() <= 3 || self.bytes <= FEW_BYTES {
            return false;
        }
        self.motions
            .front()
            .is_some_and(|first| now_us.saturating_sub(first.sent_us) >= limit)
    }

    /// Take a sample for immediate commitment. Never expire the final one.
    pub fn next(&mut self, now_us: u64) -> Option<Motion> {
        if self.held(now_us) {
            None
        } else {
            self.latest.take()
        }
    }

    /// A writer with no other work can sleep until this absolute deadline.
    pub fn next_check(&self, now_us: u64) -> Option<u64> {
        self.latest?;
        Some(if self.held(now_us) {
            now_us.saturating_add(RECHECK_US)
        } else {
            now_us
        })
    }
}

/// Virtual byte-limited FIFO in absolute microseconds. Call pop until empty
/// and sample outstanding(now_us) before writing. Configure holes before
/// enqueuing affected records or scheduling their acknowledgements. A later
/// delivery time for one record models a retransmission blocking its successors.
#[derive(Debug)]
pub struct VirtualStream<T = Motion> {
    capacity: usize,
    used: usize,
    delay: u64,
    ack_hole: Option<(u64, u64)>,
    acks: VecDeque<(u64, usize)>,
    hole: Option<(u64, u64)>,
    queue: VecDeque<(u64, usize, T)>,
}

impl<T> VirtualStream<T> {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            used: 0,
            delay: 0,
            ack_hole: None,
            acks: VecDeque::new(),
            hole: None,
            queue: VecDeque::new(),
        }
    }

    pub fn hole(&mut self, from_us: u64, to_us: u64) {
        self.hole = Some((from_us, to_us));
    }

    /// Return-path latency after the receiver pops a record. Default zero.
    pub fn ack_delay(&mut self, us: u64) {
        self.delay = us
    }
    pub fn ack_hole(&mut self, from_us: u64, to_us: u64) {
        self.ack_hole = Some((from_us, to_us))
    }
    pub fn outstanding(&mut self, now_us: u64) -> usize {
        while self.acks.front().is_some_and(|a| a.0 <= now_us) {
            self.used -= self.acks.pop_front().unwrap().1;
        }
        self.used
    }

    pub fn send(&mut self, record: T, bytes: usize, ready_us: u64) -> bool {
        if bytes == 0 || bytes > self.capacity - self.used {
            return false;
        }
        let mut due = self.queue.back().map_or(ready_us, |q| q.0.max(ready_us));
        if let Some((from, to)) = self.hole {
            if (from..to).contains(&due) {
                due = to
            }
        }
        self.used += bytes;
        self.queue.push_back((due, bytes, record));
        true
    }

    pub fn pop(&mut self, now_us: u64) -> Option<T> {
        if self.queue.front()?.0 > now_us {
            return None;
        }
        let (_, bytes, record) = self.queue.pop_front()?;
        let mut ack = now_us.saturating_add(self.delay);
        if let Some((from, to)) = self.ack_hole {
            if (from..to).contains(&ack) {
                ack = to
            }
        }
        self.acks.push_back((ack, bytes));
        Some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movement(seq: u64) -> Motion {
        Motion {
            epoch: 7,
            seq,
            cum_dx: seq as f64,
            cum_dy: -(seq as f64),
        }
    }

    #[test]
    fn no_feedback_bypasses_limits_and_no_timer_spins() {
        let mut gate = MotionGate::default();
        gate.rtt_hint(3_000);
        gate.outstanding(0, 0);
        for i in 1..=100 {
            gate.offer(movement(i), i * 1000);
            if let Some(m) = gate.next(i * 1000) {
                assert_eq!(m.seq, i);
                gate.sent(40, i * 1000);
            }
        }
        assert!(gate.next_check(100_000).unwrap() > 100_000);
        gate.outstanding(None, 100_000);
        assert_eq!(gate.next(100_000), Some(movement(100)));
        for seq in 101..=2100 {
            gate.offer(movement(seq), seq * 1000);
            assert_eq!(gate.next(seq * 1000), Some(movement(seq)));
            gate.sent(40, seq * 1000);
        }
        assert_eq!(gate.next_check(3_000_000), None);
    }

    #[test]
    fn clean_with_delayed_acks_and_large_control_writes() {
        for rtt in [300, 3000, 10_000, 43_000] {
            for step in [1000, 8000, 25000, 250000] {
                for delayed in [false, true] {
                    let mut gate = MotionGate::default();
                    let mut stream = VirtualStream::new(65536);
                    for i in 0..500 {
                        let now = i * step;
                        while stream.pop(now).is_some() {}
                        gate.outstanding(stream.outstanding(now), now);
                        if i % 41 == 0 {
                            assert!(stream.send((), 24000, now + rtt));
                            gate.sent_other(24000);
                        }
                        let m = movement(i + 1);
                        gate.offer(m, now);
                        assert_eq!(
                            gate.next(now),
                            Some(m),
                            "RTT {rtt}, step {step}, delayed {delayed}, i {i}"
                        );
                        let extra = if delayed && i % 2 == 0 {
                            step.min(200_000)
                        } else {
                            0
                        };
                        assert!(stream.send((), 56, now + rtt + extra));
                        gate.sent(56, now);
                    }
                }
            }
        }
    }

    // Each direction takes half the normal RTT. Records whose nominal delivery falls
    // in the hole become readable in order at its end. No loss in the socket.
    fn simulate(latest: bool, step: u64, rtt: u64, length: u64) -> (usize, u64) {
        let start = 500_000;
        let end = start + length;
        let mut stream = VirtualStream::new(65536);
        stream.hole(start, end);
        stream.ack_delay(rtt / 2);
        stream.ack_hole(start, end);
        let mut gate = MotionGate::default();
        let mut oldest = 0;
        let mut stale = 0;
        let mut final_motion = None;
        let mut last = 0;
        for now in (0..=end + 150_000).step_by(50) {
            while let Some((sent, m)) = stream.pop(now) {
                if now == end && sent < end {
                    stale += 1;
                    oldest = oldest.max(end - sent);
                }
                final_motion = Some(m);
            }
            if latest {
                gate.outstanding(stream.outstanding(now), now)
            }
            if now < end && now % step == 0 {
                last += 1;
                gate.offer(movement(last), now);
            }
            if stream.outstanding(now) + 40 <= 65536 {
                if let Some(m) = gate.next(now) {
                    assert!(stream.send((now, m), 40, now + rtt / 2));
                    gate.sent(40, now);
                }
            }
        }
        assert_eq!(final_motion, Some(movement(last)));
        (stale, oldest)
    }

    #[test]
    fn stale_positions_after_a_hole_or_one_retransmission() {
        println!("rtt_us rate hole_us old_n old_age_us latest_n latest_age_us");
        for rtt in [300, 3000, 43_000] {
            for step in [1000, 8000] {
                for length in [100_000, 130_000, 200_000, 1_000_000, 2_000_000] {
                    let old = simulate(false, step, rtt, length);
                    let new = simulate(true, step, rtt, length);
                    println!(
                        "{rtt} {} {length} {} {} {} {}",
                        1_000_000 / step,
                        old.0,
                        old.1,
                        new.0,
                        new.1
                    );
                    assert!(new.0 <= 4.max((rtt + 2000).div_ceil(step) as usize));
                    assert!(new.0 < old.0);
                    assert!(new.1 <= old.1);
                }
            }
        }
    }

    #[test]
    fn repeated_radio_gaps_do_not_train_a_longer_window_but_a_new_path_does() {
        let mut gate = MotionGate::default();
        let mut stream = VirtualStream::new(65536);
        for i in 0..12000u64 {
            let now = i * 1000;
            while stream.pop(now).is_some() {}
            gate.outstanding(stream.outstanding(now), now);
            gate.offer(movement(i + 1), now);
            let m = gate.next(now);
            if (500..8000).contains(&i) {
                assert_eq!(gate.age_limit(now), 5000)
            }
            if i > 11_000 {
                assert!(m.is_some());
                assert_eq!(gate.age_limit(now), 45_000)
            }
            if m.is_some() {
                let mut due = now + if i >= 8000 { 43_000 } else { 3000 };
                if (500..8000).contains(&i) {
                    let phase = due % 520_000;
                    if phase < 100_000 {
                        due += 100_000 - phase
                    } else if (200_000..330_000).contains(&phase) {
                        due += 330_000 - phase
                    }
                }
                assert!(stream.send((), 40, due));
                gate.sent(40, now);
            }
        }
    }

    #[test]
    fn checkpoints_retire_only_covered_pending_motion() {
        let mut gate = MotionGate::default();
        gate.rtt_hint(3_000);
        gate.outstanding(0, 0);
        for seq in 1..=100 {
            let t = seq * 1000;
            gate.offer(movement(seq), t);
            if gate.next(t).is_some() {
                gate.sent(40, t)
            }
        }
        assert!(gate.next_check(101000).is_some());
        let mut stream = VirtualStream::new(65536);
        stream.hole(0, 200_000);
        for (label, seq) in [
            ("press", 100),
            ("drag", 101),
            ("wheel", 102),
            ("release", 103),
            ("key", 103),
        ] {
            gate.offer(movement(seq), 101_000);
            assert!(stream.send(label, 60, 101_000));
            gate.sent_other(60);
            gate.checkpoint(movement(seq));
            assert!(gate.next_check(101_000).is_none());
        }
        gate.offer(movement(104), 102_000);
        gate.checkpoint(movement(103));
        gate.checkpoint(Motion {
            epoch: 8,
            ..movement(200)
        });
        gate.outstanding(0, 200_000);
        assert_eq!(gate.next(200_000), Some(movement(104)));
        assert_eq!(stream.pop(199_999), None);
        let events: Vec<_> = std::iter::from_fn(|| stream.pop(200_000)).collect();
        assert_eq!(events, ["press", "drag", "wheel", "release", "key"]);
    }

    #[test]
    fn acknowledgement_delay_includes_return_holes_and_serial_retransmission() {
        let mut s = VirtualStream::new(80);
        s.ack_delay(1_000);
        s.ack_hole(201_000, 301_000);
        assert!(s.send(1, 40, 201_000));
        assert!(s.send(2, 40, 2_000));
        assert!(!s.send(3, 40, 3_000));
        assert_eq!(s.pop(200_999), None);
        assert_eq!((s.pop(201_000), s.pop(201_000)), (Some(1), Some(2)));
        assert_eq!(s.outstanding(300_999), 80);
        assert_eq!(s.outstanding(301_000), 0);
    }

    #[test]
    fn startup_bounds_and_partial_mixed_acknowledgements() {
        let mut gate = MotionGate::default();
        gate.rtt_hint(3_000);
        gate.outstanding(0, 0);
        gate.sent_other(64000);
        for i in 0..1000 {
            gate.offer(movement(i + 1), 0);
            if gate.next(0).is_some() {
                gate.sent(56, 0)
            }
        }
        assert_eq!(gate.bytes, 54 * 56);
        gate.outstanding(gate.bytes + 1, 50_000);
        assert_eq!(gate.next(50_000), None);
        gate.outstanding(gate.bytes - 55, 51_000);
        assert_eq!(gate.next(51_000), None);
        gate.outstanding(0, 52_000);
        assert_eq!(gate.next(52_000), Some(movement(1000)));
    }

    #[test]
    fn first_hole_stops_at_startup_budget_and_drain_releases_the_tail() {
        let mut gate = MotionGate::default();
        for i in 0..400 {
            let t = i * 1000;
            gate.outstanding(gate.bytes, t);
            gate.offer(movement(i + 1), t);
            if gate.next(t).is_some() {
                gate.sent(40, t)
            }
        }
        assert_eq!(gate.motions.len(), 310);
        gate.outstanding(0, 400_000);
        assert_eq!(gate.next(400_000), Some(movement(400)));
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct Arrivals {
        oldest_us: u64,
        longest_gap_us: u64,
        count: usize,
    }

    // Separate the age of the position at delivery from the interval during
    // which no new position reaches the receiver. With paired ACKs only the
    // first record in each pair waits one more report on the return path.
    fn slow_path(latest: bool, rtt: u64, step: u64, paired: bool) -> [Arrivals; 2] {
        let mut gate = MotionGate::default();
        let mut stream = VirtualStream::new(65536);
        let mut stats = [Arrivals::default(); 2];
        let mut prev = None;
        let mut delivered = 0u64;
        for t in (0..6_000_000).step_by(500) {
            let extra = if paired && delivered.is_multiple_of(2) {
                step
            } else {
                0
            };
            stream.ack_delay(rtt / 2 + extra);
            if let Some(m) = stream.pop(t) {
                let m: Motion = m;
                let made = (m.seq - 1) * step;
                let window = &mut stats[usize::from(t >= 3_000_000)];
                window.count += 1;
                window.oldest_us = window.oldest_us.max(t - made);
                if let Some(last) = prev {
                    window.longest_gap_us = window.longest_gap_us.max(t - last);
                }
                prev = Some(t);
                delivered += 1;
            }
            let pending = stream.outstanding(t);
            if latest {
                gate.outstanding(pending, t);
            }
            if t % step == 0 {
                gate.offer(movement(1 + t / step), t);
            }
            if let Some(m) = gate.next(t) {
                assert!(stream.send(m, 40, t + rtt / 2));
                gate.sent(40, t);
            }
        }
        stats
    }

    #[test]
    fn clean_slow_paths_keep_the_old_age_and_cadence_including_startup() {
        let mut differences = 0;
        for rtt in [64_000, 80_000, 100_000, 200_000, 300_000] {
            for step in [1_000, 8_000] {
                for paired in [false, true] {
                    let old = slow_path(false, rtt, step, paired);
                    let new = slow_path(true, rtt, step, paired);
                    println!(
                        "slow_rtt {rtt} {} {} {} {} {} {} {} {} {} {}",
                        1_000_000 / step,
                        u8::from(paired),
                        old[0].oldest_us,
                        old[0].longest_gap_us,
                        new[0].oldest_us,
                        new[0].longest_gap_us,
                        old[1].oldest_us,
                        old[1].longest_gap_us,
                        new[1].oldest_us,
                        new[1].longest_gap_us,
                    );
                    differences += usize::from(old != new);
                }
            }
        }
        assert_eq!(differences, 0);
    }

    #[test]
    fn a_rest_preserves_the_minimum_and_an_underestimate_lasts_only_one_ack() {
        let mut gate = MotionGate::default();
        gate.outstanding(0, 0);
        gate.sent(40, 0);
        gate.outstanding(0, 3_000);
        let resume = 10_003_000;
        for i in 0..200 {
            let t = resume + i * 1000;
            gate.outstanding(gate.bytes, t);
            gate.offer(movement(i + 1), t);
            if gate.next(t).is_some() {
                gate.sent(40, t);
            }
        }
        assert_eq!(gate.motions.len(), 5);
        let mut gate = MotionGate::default();
        gate.rtt_hint(3_000);
        assert_eq!(gate.age_limit(0), 5_000);
        gate.outstanding(0, 0);
        gate.sent(40, 0);
        gate.outstanding(0, 100_000);
        assert_eq!(gate.age_limit(100_000), 102_000);
    }

    #[test]
    fn slower_after_rest_learns_within_one_window_plus_an_ack() {
        for hint_only in [false, true] {
            let mut gate = MotionGate::default();
            if hint_only {
                gate.rtt_hint(3_000);
            } else {
                gate.outstanding(0, 0);
                gate.sent(40, 0);
                gate.outstanding(0, 3_000);
            }
            let mut stream = VirtualStream::new(65536);
            let mut last_held = 0;
            let mut count = 0;
            for i in 0..5000 {
                let t = 10_003_000 + i * 1_000;
                while stream.pop(t).is_some() {}
                gate.outstanding(stream.outstanding(t), t);
                gate.offer(movement(i + 1), t);
                if let Some(m) = gate.next(t) {
                    assert!(stream.send(m, 40, t + 100_000));
                    gate.sent(40, t);
                    count += 1;
                } else {
                    last_held = i;
                }
            }
            println!("path_change hint_only={hint_only} last_hold_ms={last_held} sent={count}");
            if hint_only {
                assert_eq!(last_held, 99);
            } else {
                // The minimum changes on the first ACK after the window,
                // which can fall anywhere within the following round trip.
                assert!((2000..2100).contains(&last_held));
            }
            assert_eq!(gate.age_limit(16_000_000), 102_000);
        }
    }

    #[test]
    fn one_very_late_batch_is_not_proof_of_a_slow_path() {
        let mut gate = MotionGate::default();
        gate.outstanding(0, 0);
        gate.sent(40, 0);
        gate.sent(40, 1_000);
        gate.outstanding(0, 2_000_000);
        for i in 0..1000 {
            let t = 2_000_000 + i * 1000;
            gate.offer(movement(i + 1), t);
            if gate.next(t).is_some() {
                gate.sent(40, t);
            }
        }
        assert!(gate.bytes <= MAX_BYTES);
        assert!(!gate.slow_confirmed);
        gate.outstanding(0, 3_000_000);
        assert!(gate.slow_confirmed);
        assert_eq!(gate.next(3_000_000), Some(movement(1000)));
        gate.sent(40, 3_000_000);
        gate.outstanding(0, 3_003_000);
        assert!(!gate.slow_confirmed);
        assert_eq!(gate.age_limit(3_003_000), 5000);
    }

    #[test]
    fn a_two_second_hole_cannot_expand_the_budget_for_an_immediate_second_hole() {
        let mut gate = MotionGate::default();
        gate.outstanding(0, 0);
        gate.sent(40, 0);
        gate.outstanding(0, 3_000);
        gate.sent(40, 3_000);
        let recovered = 2_003_000;
        gate.outstanding(0, recovered);
        for i in 0..1000 {
            let t = recovered + i * 1000;
            gate.offer(movement(i + 1), t);
            if gate.next(t).is_some() {
                gate.sent(40, t);
            }
        }
        assert!(gate.bytes <= MAX_BYTES);
        gate.outstanding(0, recovered + 1_000_000);
        assert_eq!(gate.next(recovered + 1_000_000), Some(movement(1000)));
    }
}
