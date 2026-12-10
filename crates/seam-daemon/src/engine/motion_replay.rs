//! Replays pointer motion that the network delivered in one bunch.
//!
//! A radio stall freezes the remote pointer, and then every motion packet of the stall arrives
//! within a millisecond. Applied at once they are one long jump. This queue releases such a
//! bunch a few times faster than it was sent, so the pointer sweeps along the path it missed.
//!
//! Packets pass straight through unless a bunch follows a delivery gap of a display frame or
//! more, so a link that delivers motion evenly gains no delay. No packet waits longer than
//! [`MAX_DELAY`], and every other input job flushes the queue first, so clicks and keys always
//! land on the final position, exactly as without the queue.
//!
//! When stalls come one after another (a radio that keeps leaving its channel for 60 to 95 ms
//! and coming back for about as long), catching up after each one only alternates freezes and
//! sweeps. From the third stall of 50 ms or more in a row the queue stops catching up: every bunch is
//! released over the time its stall lasted and the motion that follows keeps its own spacing
//! behind it. The pointer then moves evenly, as late as the longest stall but at most
//! [`STEADY_DELAY`]: a stall longer than that shows as a freeze of the difference. This lasts
//! until the stalls stop for [`EPISODE_QUIET`] and the queue catches up as usual.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use seam_proto::{HostId, Motion};

/// A delivery gap this long is a frame in which the pointer visibly stood still.
const STALL_GAP: Duration = Duration::from_millis(16);
/// The sender never emits two motion packets less than 2 ms apart.
const BUNCH_GAP: Duration = Duration::from_millis(1);
/// How long after a stall ends a bunch may still begin (a stalled queue can arrive in pieces).
const ARM_WINDOW: Duration = Duration::from_millis(50);
/// Upper bound on what the replay adds to any packet.
pub(crate) const MAX_DELAY: Duration = Duration::from_millis(80);
const MAX_QUEUE: usize = 256;
const MIN_SPACING: Duration = Duration::from_micros(500);
const MAX_SPACING: Duration = Duration::from_micros(2500);
/// Stalls in a row, each within [`EPISODE_LINK`] of the previous one, that make an episode.
const EPISODE_STALLS: u32 = 3;
/// Only stalls this long count: three display frames in which the pointer stood still.
/// Shorter ones (jitter, a 25 ms scan dwell) are cheaper to catch up with than to play out late.
const EPISODE_STALL: Duration = Duration::from_millis(50);
const EPISODE_LINK: Duration = Duration::from_secs(2);
/// An episode ends when no stall has followed the last one for this long.
const EPISODE_QUIET: Duration = Duration::from_millis(300);
/// Replay speed relative to the speed at which the motion was sent.
pub(crate) const DEFAULT_SPEED: u32 = 3;

/// `SEAM_MOTION_REPLAY=off` applies bunches at once, as 0.8.1 did. A number from 2 to 8 sets
/// the replay speed for experiments.
pub(crate) fn speed_from_env() -> Option<u32> {
    match std::env::var("SEAM_MOTION_REPLAY").ok().as_deref() {
        Some("off" | "0") => None,
        Some(value) => Some(
            value
                .parse()
                .ok()
                .filter(|speed| (2..=8).contains(speed))
                .unwrap_or(DEFAULT_SPEED),
        ),
        None => Some(DEFAULT_SPEED),
    }
}

/// How late the pointer may run while recurring stalls are played out evenly. 0.8.3 used
/// [`MAX_DELAY`] (80 ms); the owner asked for less delay on hardware. Stalls longer than this
/// show as a short freeze again, so it is the trade between delay and evenness.
pub(crate) const STEADY_DELAY: Duration = Duration::from_millis(60);

/// `SEAM_MOTION_STEADY=off` keeps catching up after every stall, as 0.8.2 did. A number from 20
/// to 80 sets the delay limit of the even playout in milliseconds, for experiments.
pub(crate) fn steady_from_env() -> Option<Duration> {
    match std::env::var("SEAM_MOTION_STEADY").ok().as_deref() {
        Some("off" | "0") => None,
        Some(value) => Some(
            value
                .parse()
                .ok()
                .filter(|ms| (20..=80).contains(ms))
                .map_or(STEADY_DELAY, Duration::from_millis),
        ),
        None => Some(STEADY_DELAY),
    }
}

/// The bunch that is arriving: where its replay starts and ends, and its packets so far.
#[derive(Clone, Copy)]
struct Bunch {
    start: Instant,
    end: Instant,
    packets: u32,
}

pub(crate) struct MotionReplay {
    speed: Option<u32>,
    /// The delay limit of the even, late playout that recurring stalls switch to, if enabled.
    steady: Option<Duration>,
    /// The delivery gap of a stall whose bunch has not begun yet.
    stall_gap: Option<Duration>,
    /// Stalls in a row and when the latest one ended.
    stalls: u32,
    last_stall: Option<Instant>,
    bunch: Option<Bunch>,
    queue: VecDeque<(Instant, HostId, Motion)>,
    last_arrival: Option<Instant>,
    last_release: Option<Instant>,
    armed_until: Option<Instant>,
    /// Typical spacing of evenly delivered motion packets from the current source.
    natural: Duration,
    /// Packets held back and the longest hold since [`Self::take_stats`].
    held: u64,
    longest_hold: Duration,
}

impl MotionReplay {
    pub(crate) fn new(speed: Option<u32>) -> Self {
        Self {
            speed,
            steady: Some(STEADY_DELAY),
            stall_gap: None,
            stalls: 0,
            last_stall: None,
            bunch: None,
            queue: VecDeque::new(),
            last_arrival: None,
            last_release: None,
            armed_until: None,
            natural: Duration::from_millis(3),
            held: 0,
            longest_hold: Duration::ZERO,
        }
    }

    pub(crate) fn steady(mut self, steady: Option<Duration>) -> Self {
        self.steady = steady;
        self
    }

    /// Accept a motion packet that arrived at `at`. Collect it with [`Self::pop_due`].
    pub(crate) fn push(&mut self, from: HostId, motion: Motion, at: Instant) {
        let Some(speed) = self.speed else {
            self.queue.push_back((at, from, motion));
            return;
        };
        let gap = self.last_arrival.map(|prev| at.saturating_duration_since(prev));
        self.last_arrival = Some(at);
        let armed = self.armed_until.is_some_and(|until| at <= until);
        match gap {
            Some(gap) if gap >= STALL_GAP => {
                self.armed_until = Some(at + ARM_WINDOW);
                self.stall_gap = Some(gap);
            }
            // Learn the source's own rhythm from even delivery only.
            Some(gap) if !armed && self.queue.is_empty() && gap >= Duration::from_millis(2) => {
                self.natural = (self.natural * 3 + gap) / 4;
            }
            _ => {}
        }
        let bunched = armed && gap.is_some_and(|gap| gap < BUNCH_GAP);
        // The first bunched packet after a delivery gap proves that the gap was a stall.
        let stall = if bunched { self.stall_gap.take() } else { None };
        if stall.is_some_and(|gap| gap >= EPISODE_STALL) {
            let linked = self
                .last_stall
                .is_some_and(|prev| at.saturating_duration_since(prev) <= EPISODE_LINK);
            self.stalls = if linked { self.stalls + 1 } else { 1 };
            self.last_stall = Some(at);
        }
        let steady_delay = self.steady.unwrap_or(MAX_DELAY).min(MAX_DELAY);
        let episode = self.steady.is_some()
            && self.stalls >= EPISODE_STALLS
            && self
                .last_stall
                .is_some_and(|prev| at.saturating_duration_since(prev) <= EPISODE_QUIET);
        if !(episode && bunched) {
            self.bunch = None;
        }
        let mut release = at;
        if !self.queue.is_empty() || bunched {
            if self.queue.len() >= MAX_QUEUE {
                // Never fall further behind: let everything through at once.
                for entry in &mut self.queue {
                    entry.0 = entry.0.min(at);
                }
            } else if episode {
                let tail = self
                    .queue
                    .back()
                    .map(|entry| entry.0)
                    .or(self.last_release)
                    .map_or(at, |tail| tail.max(at));
                if bunched {
                    // The bunch was sent over the time its stall lasted: release it over the
                    // same time. Its size is only known once it has arrived, so the packets
                    // already queued move up as it grows.
                    let bunch = self.bunch.get_or_insert(Bunch {
                        start: tail,
                        end: (tail + stall.unwrap_or(self.natural))
                            .min(at + steady_delay)
                            .max(tail),
                        packets: 0,
                    });
                    bunch.packets += 1;
                    let Bunch { start, end, packets } = *bunch;
                    release = end.max(at);
                    let queued = self.queue.len();
                    for behind in 1..packets.min(queued as u32 + 1) {
                        let due = start + (end - start) * (packets - behind) / packets;
                        let entry = &mut self.queue[queued - behind as usize];
                        entry.0 = entry.0.min(due);
                    }
                } else {
                    // Motion behind the queue keeps the spacing it arrived with.
                    let spacing = gap.filter(|gap| *gap < STALL_GAP).unwrap_or(self.natural);
                    release = (tail + spacing).min(at + steady_delay).max(at);
                }
            } else if let Some(prev) = self.last_release {
                let mut spacing = (self.natural / speed).clamp(MIN_SPACING, MAX_SPACING);
                let waiting = self.queue.len() as u32 + 1;
                if spacing * waiting > MAX_DELAY {
                    // A long stall: replay faster, evenly, instead of ending with a jump.
                    spacing = MAX_DELAY / waiting;
                    for (i, entry) in self.queue.iter_mut().enumerate() {
                        entry.0 = entry.0.min(at + spacing * (i as u32 + 1));
                    }
                }
                let prev = self.queue.back().map_or(prev, |entry| entry.0);
                release = (prev + spacing).clamp(at, at + MAX_DELAY);
            }
        }
        if release > at {
            self.held += 1;
            self.longest_hold = self.longest_hold.max(release - at);
        }
        self.last_release = Some(release);
        self.queue.push_back((release, from, motion));
        // A bunch can arrive out of order. Replay it in the order it was sent: the release
        // times stay where they are and the packets move between them.
        let mut i = self.queue.len() - 1;
        while i > 0 {
            let (older, newer) = (self.queue[i - 1], self.queue[i]);
            if older.1 != newer.1
                || older.2.epoch != newer.2.epoch
                || older.2.seq <= newer.2.seq
            {
                break;
            }
            self.queue[i - 1] = (older.0, newer.1, newer.2);
            self.queue[i] = (newer.0, older.1, older.2);
            i -= 1;
        }
    }

    /// The next packet whose turn has come, oldest first.
    pub(crate) fn pop_due(&mut self, now: Instant) -> Option<(HostId, Motion)> {
        if self.queue.front()?.0 > now {
            return None;
        }
        self.queue.pop_front().map(|(_, from, motion)| (from, motion))
    }

    /// When the oldest held packet is due.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.queue.front().map(|entry| entry.0)
    }

    /// Everything still held, oldest first. The caller applies it at once.
    pub(crate) fn flush(&mut self) -> impl Iterator<Item = (HostId, Motion)> + '_ {
        // The pointer is now where the newest packet put it: nothing is left to queue behind.
        self.last_release = None;
        self.bunch = None;
        self.queue.drain(..).map(|(_, from, motion)| (from, motion))
    }

    /// Packets held back and the longest hold in microseconds since the previous call.
    pub(crate) fn take_stats(&mut self) -> (u64, u64) {
        let stats = (self.held, self.longest_hold.as_micros() as u64);
        self.held = 0;
        self.longest_hold = Duration::ZERO;
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(seq: u64) -> Motion {
        Motion {
            epoch: 1,
            seq,
            cum_dx: seq as f64,
            cum_dy: 0.0,
        }
    }

    /// Feed arrivals in order and return when each sequence number is released.
    fn run(replay: &mut MotionReplay, start: Instant, arrivals_us: &[u64]) -> Vec<u64> {
        let host = HostId::from_u128(7);
        let mut released = vec![0; arrivals_us.len()];
        let mut collect = |replay: &mut MotionReplay, until: Instant| {
            while let Some(due) = replay.next_due().filter(|due| *due <= until) {
                let (_, m) = replay.pop_due(due).unwrap();
                released[m.seq as usize - 1] = (due - start).as_micros() as u64;
            }
        };
        for (i, us) in arrivals_us.iter().enumerate() {
            let at = start + Duration::from_micros(*us);
            collect(replay, at);
            replay.push(host, motion(i as u64 + 1), at);
        }
        collect(replay, start + Duration::from_secs(60));
        released
    }

    #[test]
    fn even_delivery_passes_straight_through() {
        let start = Instant::now();
        // 3 ms pacing, then a 300 ms pause of the hand, then 2 ms pacing with 0.9 ms jitter.
        let mut arrivals: Vec<u64> = (0..100).map(|i| i * 3_000).collect();
        arrivals.extend((0..100).map(|i| 600_000 + i * 2_000 + (i % 2) * 900));
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        assert_eq!(run(&mut replay, start, &arrivals), arrivals);
        assert_eq!(replay.take_stats(), (0, 0));
    }

    #[test]
    fn a_bunch_without_a_stall_before_it_is_not_delayed() {
        let start = Instant::now();
        // The receiving thread was briefly busy: three packets land together, 6 ms after the last.
        let arrivals = [0, 3_000, 6_000, 12_000, 12_050, 12_100, 15_000];
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        assert_eq!(run(&mut replay, start, &arrivals), arrivals);
    }

    #[test]
    fn a_stalled_bunch_is_replayed_three_times_faster_than_it_was_sent() {
        let start = Instant::now();
        // Even 3 ms delivery, a 99 ms radio stall, then the 33 packets of the stall together,
        // then even delivery again.
        let mut arrivals: Vec<u64> = (0..20).map(|i| i * 3_000).collect();
        let resume = 19 * 3_000 + 102_000;
        arrivals.extend((0..33).map(|i| resume + i * 20));
        arrivals.extend((1..=40).map(|i| resume + i * 3_000));
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run(&mut replay, start, &arrivals);

        assert_eq!(released[..21], arrivals[..21], "the freeze ends at once");
        let bunch = &released[20..53];
        let steps: Vec<u64> = bunch.windows(2).map(|w| w[1] - w[0]).collect();
        assert!(steps.iter().all(|s| (980..=1_000).contains(s)), "{steps:?}");
        // Later packets queue behind the bunch and the backlog drains: delay only shrinks.
        let delay: Vec<u64> = released[53..]
            .iter()
            .zip(&arrivals[53..])
            .map(|(out, arrived)| out - arrived)
            .collect();
        assert!(delay.windows(2).all(|w| w[1] <= w[0]), "{delay:?}");
        assert_eq!(delay.last(), Some(&0), "caught up: {delay:?}");
        assert!(released.windows(2).all(|w| w[0] <= w[1]), "order kept");
        let (held, longest) = replay.take_stats();
        assert!(held >= 32 && (30_000..=33_000).contains(&longest), "{held} {longest}");
    }

    #[test]
    fn a_slower_source_is_replayed_at_its_own_rhythm_and_never_held_too_long() {
        let start = Instant::now();
        // A 125 Hz mouse: 8 ms spacing, then a 96 ms stall delivered together.
        let mut arrivals: Vec<u64> = (0..30).map(|i| i * 8_000).collect();
        let resume = 29 * 8_000 + 104_000;
        arrivals.extend((0..12).map(|i| resume + i * 10));
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run(&mut replay, start, &arrivals);
        let steps: Vec<u64> = released[30..].windows(2).map(|w| w[1] - w[0]).collect();
        assert!(steps.iter().all(|s| (2_480..=2_500).contains(s)), "{steps:?}");

        // A 400 ms stall would take 125 ms at that rhythm: it is replayed evenly in 80 ms.
        let resume = resume + 500_000;
        let mut long: Vec<u64> = (0..50).map(|i| resume + i * 10).collect();
        long.insert(0, 0);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        replay.natural = Duration::from_millis(8);
        let released = run(&mut replay, start, &long);
        let steps: Vec<u64> = released[1..].windows(2).map(|w| w[1] - w[0]).collect();
        assert!(steps[1..].iter().all(|s| (1_500..=1_700).contains(s)), "{steps:?}");
        let worst = released
            .iter()
            .zip(&long)
            .map(|(out, arrived)| out - arrived)
            .max()
            .unwrap();
        assert!(worst <= MAX_DELAY.as_micros() as u64, "{worst}");
    }

    /// A hand moving at 3 ms per packet across a radio that is away for 80 ms and back for
    /// 55 ms, `stalls` times, then steady again. Returns arrivals in send order.
    fn recurring_stalls(stalls: u64) -> Vec<u64> {
        let (away, cycle) = (80_000, 135_000);
        let episode = 300_000..300_000 + stalls * cycle;
        (0..(episode.end + 600_000) / 3_000)
            .map(|i| {
                let sent = i * 3_000;
                let phase = sent.saturating_sub(episode.start) % cycle;
                if episode.contains(&sent) && phase < away {
                    // Held until the radio is back, then delivered in order within the bunch.
                    sent - phase + away + phase / 3_000 * 20
                } else {
                    sent
                }
            })
            .collect()
    }

    fn longest_pause(released: &[u64], from_us: u64) -> u64 {
        released
            .windows(2)
            .filter(|w| w[0] >= from_us)
            .map(|w| w[1] - w[0])
            .max()
            .unwrap()
    }

    #[test]
    fn recurring_stalls_are_played_out_evenly_instead_of_freeze_and_sweep() {
        let start = Instant::now();
        let arrivals = recurring_stalls(10);
        let third_stall_over = 300_000 + 2 * 135_000 + 80_000;
        let episode_over = 300_000 + 10 * 135_000;

        let mut catch_up = MotionReplay::new(Some(DEFAULT_SPEED)).steady(None);
        let before = run(&mut catch_up, start, &arrivals);
        // Catching up after every stall: the pointer stands still for most of each stall.
        assert!(longest_pause(&before, third_stall_over) >= 70_000);

        // A delay limit as long as the stalls hides them completely.
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED)).steady(Some(MAX_DELAY));
        let released = run(&mut replay, start, &arrivals);
        // The first two stalls are handled as before.
        let early = arrivals.iter().take_while(|at| **at < third_stall_over).count();
        assert_eq!(released[..early - 30], before[..early - 30]);
        // From the third stall on the pointer never stands still for a display frame.
        let pause = longest_pause(&released, third_stall_over);
        assert!(pause < 16_000, "longest pause {pause} us");
        assert!(released.windows(2).all(|w| w[0] <= w[1]), "order kept");
        let delay: Vec<u64> = released.iter().zip(&arrivals).map(|(out, at)| out - at).collect();
        assert!(delay.iter().all(|d| *d <= MAX_DELAY.as_micros() as u64));

        // The default limit is shorter than these stalls: the pointer is never later than the
        // limit and stands still only for what the limit does not cover.
        let limit = STEADY_DELAY.as_micros() as u64;
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run(&mut replay, start, &arrivals);
        assert_eq!(released[..early - 30], before[..early - 30]);
        let pause = longest_pause(&released, third_stall_over);
        assert!(pause <= 80_000 - limit + 4_000, "longest pause {pause} us");
        assert!(released.windows(2).all(|w| w[0] <= w[1]), "order kept");
        let delay: Vec<u64> = released.iter().zip(&arrivals).map(|(out, at)| out - at).collect();
        let late = arrivals.iter().position(|at| *at >= third_stall_over).unwrap();
        assert!(delay[late..].iter().all(|d| *d <= limit), "never later than the limit");
        // Once the stalls stop the queue catches up and motion passes straight through again.
        let settled = arrivals.iter().position(|at| *at >= episode_over + 450_000).unwrap();
        assert!(delay[settled..].iter().all(|d| *d == 0), "{:?}", &delay[settled..]);
    }

    #[test]
    fn two_stalls_in_a_row_or_stalls_far_apart_still_catch_up() {
        let start = Instant::now();
        let arrivals = recurring_stalls(2);
        let mut catch_up = MotionReplay::new(Some(DEFAULT_SPEED)).steady(None);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        assert_eq!(run(&mut replay, start, &arrivals), run(&mut catch_up, start, &arrivals));

        // One stall every 2.5 s is never an episode.
        let far: Vec<u64> = (0..4_000u64)
            .map(|i| {
                let sent = i * 3_000;
                let phase = sent % 2_500_000;
                if phase < 90_000 { sent - phase + 90_000 + phase / 3_000 * 20 } else { sent }
            })
            .collect();
        let mut catch_up = MotionReplay::new(Some(DEFAULT_SPEED)).steady(None);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        assert_eq!(run(&mut replay, start, &far), run(&mut catch_up, start, &far));
    }

    #[test]
    fn flushing_hands_back_everything_in_order_and_off_never_holds() {
        let start = Instant::now();
        let host = HostId::from_u128(7);
        let at = |us| start + Duration::from_micros(us);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        replay.push(host, motion(1), at(0));
        assert!(replay.pop_due(at(0)).is_some());
        for seq in 2..=6 {
            replay.push(host, motion(seq), at(100_000 + seq * 10));
        }
        assert_eq!(replay.pop_due(at(100_100)).map(|(_, m)| m.seq), Some(2));
        assert_eq!(replay.pop_due(at(100_100)), None);
        let rest: Vec<u64> = replay.flush().map(|(_, m)| m.seq).collect();
        assert_eq!(rest, [3, 4, 5, 6]);
        assert_eq!(replay.next_due(), None);
        // The next packet of the bunch is not scheduled behind releases that never happened.
        replay.push(host, motion(7), at(100_500));
        assert_eq!(replay.next_due(), Some(at(100_500)));

        let mut off = MotionReplay::new(None);
        for seq in 1..=5 {
            off.push(host, motion(seq), at(500_000 + seq * 10));
            assert_eq!(off.pop_due(at(500_000 + seq * 10)).map(|(_, m)| m.seq), Some(seq));
        }
    }

    #[test]
    fn a_shuffled_bunch_is_replayed_in_the_order_it_was_sent() {
        let start = Instant::now();
        let host = HostId::from_u128(7);
        let at = |us| start + Duration::from_micros(us);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        replay.push(host, motion(1), at(0));
        assert!(replay.pop_due(at(0)).is_some());
        for (i, seq) in [4, 9, 6, 2, 8, 3, 7, 5].into_iter().enumerate() {
            replay.push(host, motion(seq), at(100_000 + i as u64 * 10));
        }
        let mut order = Vec::new();
        let mut times = Vec::new();
        while let Some(due) = replay.next_due() {
            times.push(due);
            order.push(replay.pop_due(due).unwrap().1.seq);
        }
        assert_eq!(order, [2, 3, 4, 5, 6, 7, 8, 9]);
        assert!(times.windows(2).all(|w| w[0] <= w[1]));
    }

    #[test]
    fn a_flood_is_let_through_instead_of_queued_without_bound() {
        let start = Instant::now();
        let host = HostId::from_u128(7);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        replay.push(host, motion(1), start);
        let resume = start + Duration::from_millis(200);
        for seq in 2..=(MAX_QUEUE as u64 + 10) {
            replay.push(host, motion(seq), resume + Duration::from_micros(seq));
        }
        let mut out = 0;
        while replay.pop_due(resume + Duration::from_millis(1)).is_some() {
            out += 1;
        }
        assert!(out > MAX_QUEUE, "{out}");
    }
}
