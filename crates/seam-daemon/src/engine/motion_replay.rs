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
//! sweeps. From the third stall of 50 ms or more in a row, from the second when it follows the
//! first within a second, and from the first for ten seconds after such an episode, the
//! queue stops catching up: every bunch is
//! released over the time its stall lasted and the motion that follows keeps its own spacing
//! behind it. The pointer then moves evenly, as late as the longest stall but at most
//! [`STEADY_DELAY`]: a stall longer than that shows as a freeze of the difference.
//!
//! That lasts for the whole session of stalls: until no stall has been seen for
//! [`SESSION_IDLE`], or motion has arrived evenly for [`SESSION_CALM_SHORT`]. A stall can only
//! be seen while the hand moves, so the delay must outlast the pauses of the hand: a movement
//! that starts inside a session starts as late as the playout runs, or its first stall would
//! freeze it. A session that ends in the middle of a movement lets the pointer gain on the
//! hand by a quarter of its speed ([`EXIT_SPEED_PCT`]) until nothing is held; the next
//! movement starts on time.

use std::collections::VecDeque;
use std::env::VarError;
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
/// Stalls in a row, each within [`EPISODE_CLOSE`] of the previous one, that make an episode.
/// The measured radio comes back for 55 ms between stalls, so the second stall already tells:
/// 0.8.5 waited for the third and froze twice at the start of every episode. Two stalls
/// further apart (W2 has them 1.4 s apart) are still caught up with one by one.
const EPISODE_CLOSE_STALLS: u32 = 2;
const EPISODE_CLOSE: Duration = Duration::from_millis(1000);
/// A radio that had an episode this recently is having the next one: its first stall counts
/// as the start. The measured episodes came 2.5 s apart, further than [`EPISODE_LINK`].
const EPISODE_MEMORY: Duration = Duration::from_secs(10);
/// Packets that must follow the first one within [`BUNCH_GAP`] of each other before a delivery
/// gap starts an episode. A pause of the hand followed by two packets that a retry or jitter
/// pushed together looks like a stall with one packet in it; 0.8.5 took that for a stall and
/// ran up to 60 ms late on links that only lose or delay single packets.
const EPISODE_BUNCH: u32 = 3;
/// Only stalls this long count: three display frames in which the pointer stood still.
/// Shorter ones (jitter, a 25 ms scan dwell) are cheaper to catch up with than to play out late.
const EPISODE_STALL: Duration = Duration::from_millis(50);
const EPISODE_LINK: Duration = Duration::from_secs(2);
/// An episode ends when no stall has followed the last one for this long.
const EPISODE_QUIET: Duration = Duration::from_millis(300);
/// A session of recurring stalls (the measured ones last 11 to 99 s, with a stall every quarter
/// of a second) is believed to go on for this long after the last stall that was seen. Stalls
/// can only be seen while the hand moves, so a hand at rest tells nothing.
const SESSION_IDLE: Duration = Duration::from_secs(10);
/// ...or until motion has arrived evenly for this long: more than one cycle of the measured
/// radio (0.52 s, two stalls), so the session is over. What 0.8.5 waited for.
const SESSION_CALM: Duration = Duration::from_millis(600);
/// What the session waits for now: longer than the widest gap between two stalls of a session
/// (0.42 s measured), and a quarter less of the session's delay on a link that is fine again.
const SESSION_CALM_SHORT: Duration = Duration::from_millis(450);
/// When a session ends in the middle of a movement, the motion still held is shown this much
/// faster than the hand made it, in percent, until the pointer has caught up: a quarter of a
/// second for 60 ms. Catching up at the replay speed, three times as fast, showed as a leap.
const EXIT_SPEED_PCT: u32 = 125;
/// A keepalive this much later than the link's best was held by a radio that was away. More
/// than per-packet jitter and a retry add (30 ms in the bench's worst link).
const IDLE_LATE: Duration = Duration::from_millis(40);
/// A keepalive later than this was held up by something: not proof of a stall, but not calm.
const IDLE_DISTURBED: Duration = Duration::from_millis(16);
/// Two late keepalives are two stalls when they are at least this far apart: the measured
/// radio's absences end 220 ms apart or more, and one absence of 100 ms holds one keepalive.
const IDLE_APART: Duration = Duration::from_millis(150);
/// Punctual keepalives in a row, no more than [`IDLE_STEP`] apart, that show a link at rest to
/// be calm. Keepalives come every 100 ms; against the radio's 260 ms rhythm ten of them in a
/// row cannot all miss an absence of 60 ms (eight leave no part of the cycle 44 ms wide
/// unsampled).
const IDLE_CALM_SAMPLES: u32 = 10;
const IDLE_STEP: Duration = Duration::from_millis(250);
/// The link's best is the smallest offset of this many seconds: the two clocks drift apart
/// by well under a millisecond in that time.
const IDLE_FLOOR: Duration = Duration::from_secs(20);
/// The measured radio leaves on a rhythm: 16 slots of peer-to-peer Wi-Fi, 0.52 s, with two
/// absences in it. The cycle is learned from the stalls between 512 and 532 ms.
const PHASE_CYCLE: Duration = Duration::from_millis(522);
const PHASE_CYCLE_RANGE: (Duration, Duration) = (Duration::from_millis(512), Duration::from_millis(532));
/// A stall that begins this close to where an earlier one says it should was foretold.
const PHASE_TOLERANCE: Duration = Duration::from_millis(15);
/// A longer delivery gap may hide a pause of the hand: it does not say when the radio left.
const PHASE_STALL_MAX: Duration = Duration::from_millis(130);
/// Places in the cycle that are remembered: the measured radio leaves at two.
const PHASE_STARTS: usize = 4;
/// The rhythm is trusted while this many of the last four stalls were foretold...
const PHASE_HITS: u32 = 3;
/// ...and the last stall was seen no longer ago than this (the cycle is known to a millisecond
/// or two, so the forecast is good for some ten cycles).
const PHASE_MEMORY: Duration = Duration::from_secs(5);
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

const DEFAULT_SKIP: Option<Duration> = None;

fn skip_from_env() -> Option<Duration> {
    parse_skip(std::env::var("SEAM_MOTION_SKIP"), std::env::var("SEAM_MOTION_SKIP_MS"))
}

fn parse_skip(switch: Result<String, VarError>, bound: Result<String, VarError>) -> Option<Duration> {
    if switch.as_deref() != Ok("on") {
        return DEFAULT_SKIP;
    }
    let ms = match bound {
        Ok(s) => s.parse::<u64>().ok().filter(|x| (160..=2000).contains(x))?,
        Err(VarError::NotPresent) => 200,
        Err(VarError::NotUnicode(_)) => return None,
    };
    Some(Duration::from_millis(ms))
}

/// `SEAM_MOTION_EPISODE=0.8.5` starts an episode the way 0.8.5 did, for comparison on hardware.
pub(crate) fn tuning_from_env() -> Tuning {
    match std::env::var("SEAM_MOTION_EPISODE").ok().as_deref() {
        Some("0.8.5" | "old") => Tuning::v0_8_5(),
        _ => {
            let (session_calm, exit_speed_pct) = exit_from_env();
            Tuning {
                skip_after: skip_from_env(),
                idle_evidence: idle_evidence_from_env(),
                phase: phase_from_env(),
                session_calm,
                exit_speed_pct,
                ..Tuning::for_rests(std::env::var("SEAM_MOTION_RESTS").ok().as_deref())
            }
        }
    }
}

/// `SEAM_MOTION_EXIT=off` ends a session as before: after 600 ms of even motion, with the
/// motion still held caught up at the replay speed. `calm_ms,speed_pct` sets both for
/// experiments on hardware (200 to 2000 ms, 100 to 300 percent).
pub(crate) fn exit_from_env() -> (Duration, Option<u32>) {
    let value = std::env::var("SEAM_MOTION_EXIT").ok();
    let parsed = value.as_deref().and_then(|value| {
        let (calm, pct) = value.split_once(',')?;
        let calm = calm.trim().parse::<u64>().ok().filter(|calm| (200..=2000).contains(calm))?;
        let pct = pct.trim().parse::<u32>().ok().filter(|pct| (100..=300).contains(pct))?;
        Some((Duration::from_millis(calm), Some(pct)))
    });
    match (value.as_deref(), parsed) {
        (_, Some(parsed)) => parsed,
        (Some("off" | "0"), None) => (SESSION_CALM, None),
        _ => (SESSION_CALM_SHORT, Some(EXIT_SPEED_PCT)),
    }
}

/// `SEAM_MOTION_IDLE=off` ignores what keepalives tell about the link while the hand rests,
/// as before, for comparison on hardware.
pub(crate) fn idle_evidence_from_env() -> bool {
    !matches!(std::env::var("SEAM_MOTION_IDLE").ok().as_deref(), Some("off" | "0"))
}

/// A playout that is latest where the radio is about to leave and catches up in between.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PhaseTuning {
    /// The delay when an absence is due.
    pub peak: Duration,
    /// How fast the delay falls after an absence and rises before the next, in percent: the
    /// pointer then moves that much faster or slower than the hand did.
    pub slew_pct: u32,
    /// The delay never falls below this: what an absence at an unknown place in the cycle meets.
    pub floor: Duration,
}

/// What `SEAM_MOTION_PHASE=on` runs: of the settings measured, the one that froze least for
/// no more median delay (round 4 of the pointer delay measurements).
pub(crate) const PHASE_TRIAL: PhaseTuning =
    PhaseTuning { peak: Duration::from_millis(70), slew_pct: 20, floor: Duration::from_millis(55) };

/// Off unless `SEAM_MOTION_PHASE` is set on the controlled computer: `on` runs [`PHASE_TRIAL`],
/// `peak,slew,floor` (for example `60,20,45`) sets the delay before an absence (40 to 80 ms),
/// the slew (5 to 50 percent) and the least delay (0 to the peak), for experiments.
pub(crate) fn phase_from_env() -> Option<PhaseTuning> {
    let value = std::env::var("SEAM_MOTION_PHASE").ok()?;
    if matches!(value.as_str(), "on" | "1") {
        return Some(PHASE_TRIAL);
    }
    let mut numbers = value.split(',').map(|n| n.trim().parse::<u64>().ok());
    let (peak, slew, floor) = (numbers.next()??, numbers.next()??, numbers.next()??);
    ((40..=80).contains(&peak) && (5..=50).contains(&slew) && floor <= peak).then(|| PhaseTuning {
        peak: Duration::from_millis(peak),
        slew_pct: slew as u32,
        floor: Duration::from_millis(floor),
    })
}

/// The rhythm of the radio's absences, learned from the stalls that motion showed.
#[derive(Debug)]
struct Phase {
    /// When the last stall began at each place in the cycle where one was seen, oldest first.
    starts: VecDeque<Instant>,
    cycle: Duration,
    /// Whether each of the last stalls was foretold, newest in the lowest bit.
    foretold: u8,
    seen: u32,
}

impl Phase {
    fn new() -> Self {
        Self { starts: VecDeque::new(), cycle: PHASE_CYCLE, foretold: 0, seen: 0 }
    }

    /// A stall began at `start`.
    fn observe(&mut self, start: Instant) {
        if self.starts.back().is_some_and(|last| start.saturating_duration_since(*last) > PHASE_MEMORY) {
            *self = Self::new();
        }
        // Was it foretold by an earlier one, a whole number of cycles before?
        let mut best: Option<(Duration, Duration, u32, usize)> = None;
        for (i, earlier) in self.starts.iter().enumerate() {
            let since = start.saturating_duration_since(*earlier);
            let cycles = ((since.as_micros() + self.cycle.as_micros() / 2) / self.cycle.as_micros()) as u32;
            if cycles == 0 {
                continue;
            }
            let off = since.abs_diff(self.cycle * cycles);
            if off <= PHASE_TOLERANCE && best.is_none_or(|(least, _, _, _)| off < least) {
                best = Some((off, since, cycles, i));
            }
        }
        if let Some((_, since, cycles, i)) = best {
            let measured = since / cycles;
            self.cycle = ((self.cycle * 3 + measured) / 4).clamp(PHASE_CYCLE_RANGE.0, PHASE_CYCLE_RANGE.1);
            // The same place in the cycle, seen again: one entry for each place.
            self.starts.remove(i);
        }
        self.foretold = (self.foretold << 1 | u8::from(best.is_some())) & 0xF;
        self.seen += 1;
        self.starts.push_back(start);
        if self.starts.len() > PHASE_STARTS {
            self.starts.pop_front();
        }
    }

    /// When the radio is next expected to leave, if its rhythm is known at `now`.
    fn next_absence(&self, now: Instant) -> Option<Instant> {
        let fresh = self.starts.back().is_some_and(|last| now.saturating_duration_since(*last) <= PHASE_MEMORY);
        if !fresh || self.seen < 4 || self.foretold.count_ones() < PHASE_HITS {
            return None;
        }
        self.starts
            .iter()
            .filter(|start| now.saturating_duration_since(**start) <= PHASE_MEMORY)
            .map(|start| {
                let since = now.saturating_duration_since(*start);
                let cycles = (since.as_micros() / self.cycle.as_micros()) as u32 + 1;
                *start + self.cycle * cycles
            })
            .min()
    }
}

/// When recurring stalls count as an episode. The product runs the default; the weak-link
/// bench compares it with what 0.8.5 shipped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Tuning {
    /// None leaves delivery and replay unchanged.
    pub skip_after: Option<Duration>,
    /// Stalls in a row that make an episode.
    pub episode_stalls: u32,
    /// Ignore crossings and require a larger backlog after a proven rest.
    pub rest_guard: bool,
    /// Do not renew a session from a pair on a link that delivers pairs even in normal motion.
    pub jitter_guard: bool,
    /// Stalls in a row within [`EPISODE_CLOSE`] of each other that make an episode.
    pub episode_close_stalls: u32,
    /// An episode ends when no stall has followed the last one for this long.
    pub episode_quiet: Duration,
    /// How long after an episode a single stall starts the next one at once.
    pub episode_memory: Option<Duration>,
    /// Packets that must arrive together after a delivery gap before the gap counts as a stall
    /// of an episode. One packet is what 0.8.5 asked for.
    pub episode_bunch: u32,
    /// Keep the even playout, and its delay, for a whole session of stalls (this long after the
    /// last stall, or until [`SESSION_CALM`] of even motion), also across pauses of the hand.
    /// Without it the episode ends [`Self::episode_quiet`] after the last stall, and every
    /// movement that starts after a pause starts on time and freezes at its first stall.
    pub session_idle: Option<Duration>,
    /// Let the keepalives of a link at rest start and end a session ([`MotionReplay::link_sample`]).
    /// Without it only motion can show a stall, so the first movement of a session freezes at
    /// its first two stalls and the first movement after one starts late.
    pub idle_evidence: bool,
    /// Follow the rhythm of the radio's absences once it is known ([`PhaseTuning`]). Without
    /// it, which is the default, the delay of a session is [`STEADY_DELAY`] throughout.
    pub phase: Option<PhaseTuning>,
    /// Even motion that ends a session ([`SESSION_CALM_SHORT`]; 0.8.5 waited [`SESSION_CALM`]).
    pub session_calm: Duration,
    /// How fast the motion still held is shown when a session ends in the middle of a
    /// movement, in percent of the speed it was made at. Without it the held motion is caught
    /// up at the replay speed, as after a single stall.
    pub exit_speed_pct: Option<u32>,
}

impl Tuning {
    pub(crate) fn for_rests(value: Option<&str>) -> Self {
        Self {
            rest_guard: value != Some("off"),
            jitter_guard: value == Some("round9"),
            ..Self::default()
        }
    }

    /// What 0.8.5 shipped.
    pub(crate) const fn v0_8_5() -> Self {
        Self {
            skip_after: None,
            episode_stalls: 3,
            rest_guard: false,
            jitter_guard: false,
            episode_close_stalls: u32::MAX,
            episode_quiet: EPISODE_QUIET,
            episode_memory: None,
            episode_bunch: 1,
            session_idle: None,
            idle_evidence: false,
            phase: None,
            session_calm: SESSION_CALM,
            exit_speed_pct: None,
        }
    }
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            skip_after: None,
            episode_stalls: EPISODE_STALLS,
            rest_guard: true,
            jitter_guard: false,
            episode_close_stalls: EPISODE_CLOSE_STALLS,
            episode_quiet: EPISODE_QUIET,
            episode_memory: Some(EPISODE_MEMORY),
            episode_bunch: EPISODE_BUNCH,
            session_idle: Some(SESSION_IDLE),
            idle_evidence: true,
            phase: None,
            session_calm: SESSION_CALM_SHORT,
            exit_speed_pct: Some(EXIT_SPEED_PCT),
        }
    }
}

/// The bunch that is arriving: where its replay starts and ends, and its packets so far.
#[derive(Clone, Copy)]
struct Bunch {
    start: Instant,
    end: Instant,
    packets: u32,
}

/// What the keepalives of one link have shown while no motion crossed it. A computer sends
/// one every 100 ms while it sends nothing else, stamped with its own clock, so each one is
/// a measurement of the link at a moment when the hand rests.
#[derive(Debug, Default)]
struct IdleLink {
    /// The smallest offset of each second, for the link's best over [`IDLE_FLOOR`].
    floors: VecDeque<(Instant, i64)>,
    /// When the last two late keepalives arrived that were [`IDLE_APART`] apart, older first.
    late: [Option<Instant>; 2],
    /// Punctual keepalives in a row and when the last one arrived.
    punctual: u32,
    last: Option<Instant>,
    /// When the last sample was due at this link's baseline delay.
    due: Option<Instant>,
    /// When [`IDLE_CALM_SAMPLES`] punctual keepalives in a row were last complete.
    calm: Option<Instant>,
}

impl IdleLink {
    fn sample(&mut self, at: Instant, offset_us: i64) {
        match self.floors.back_mut() {
            Some((second, floor)) if at.saturating_duration_since(*second) < Duration::from_secs(1) => {
                *floor = (*floor).min(offset_us);
            }
            _ => self.floors.push_back((at, offset_us)),
        }
        while self.floors.front().is_some_and(|(second, _)| at.saturating_duration_since(*second) > IDLE_FLOOR) {
            self.floors.pop_front();
        }
        let floor = self.floors.iter().map(|(_, floor)| *floor).min().unwrap_or(offset_us);
        let excess = Duration::from_micros((offset_us - floor).max(0) as u64);
        if excess > IDLE_FLOOR {
            // Not a delay: the sender's clock started again. Begin from this sample.
            *self = Self::default();
            self.floors.push_back((at, offset_us));
            self.last = Some(at);
            return;
        }
        let in_step = self.last.is_some_and(|prev| at.saturating_duration_since(prev) <= IDLE_STEP);
        self.last = Some(at);
        self.due = at.checked_sub(excess);
        if excess >= IDLE_DISTURBED {
            self.punctual = 0;
            if excess >= IDLE_LATE && self.late[1].is_none_or(|prev| at.saturating_duration_since(prev) >= IDLE_APART) {
                self.late = [self.late[1], Some(at)];
            }
            return;
        }
        self.punctual = if in_step { self.punctual + 1 } else { 1 };
        if self.punctual >= IDLE_CALM_SAMPLES {
            self.calm = Some(at);
        }
    }

    /// The end of the second of two stalls within [`EPISODE_CLOSE`] of each other.
    fn session_seen(&self) -> Option<Instant> {
        match self.late {
            [Some(first), Some(second)] if second.saturating_duration_since(first) <= EPISODE_CLOSE => Some(second),
            _ => None,
        }
    }
}

pub(crate) struct MotionReplay {
    /// The session in force was started by keepalives and no motion has shown a stall since.
    idle_engaged: bool,
    /// The last stall that motion showed.
    motion_stall: Option<Instant>,
    /// The last packet was inside a session, and the session ended with motion still held.
    was_episode: bool,
    leaving: bool,
    phase: Phase,
    /// Links at rest, by the computer at the other end.
    idle: Vec<(HostId, IdleLink)>,
    speed: Option<u32>,
    /// The delay limit of the even, late playout that recurring stalls switch to, if enabled.
    steady: Option<Duration>,
    tuning: Tuning,
    recovery: Option<super::motion_skip::Recovery>,
    /// When the latest episode was last seen, for [`Tuning::episode_memory`].
    last_episode: Option<Instant>,
    /// Packets of the current bunch so far.
    bunched: u32,
    /// For how long motion has arrived evenly since the last stall.
    calm: Duration,
    /// The only queued packet came after a pause and waits as the start of a movement. If the
    /// next one arrives with it, it was the head of a stalled bunch instead.
    dry_start: bool,
    /// The delivery gap of a stall whose bunch has not begun yet.
    stall_gap: Option<Duration>,
    /// Stalls in a row and when the latest one ended.
    stalls: u32,
    /// Stalls in a row within [`EPISODE_CLOSE`] of each other.
    close_stalls: u32,
    last_stall: Option<Instant>,
    bunch: Option<Bunch>,
    queue: VecDeque<(Instant, HostId, Motion, super::Stamp)>,
    last_arrival: Option<Instant>,
    latest_epoch: Option<u64>,
    last_sender: Option<HostId>,
    jitter_pairs: [Option<(HostId, Instant)>; 8],
    crossing_gap: bool,
    rested: bool,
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
            idle_engaged: false,
            motion_stall: None,
            phase: Phase::new(),
            idle: Vec::new(),
            speed,
            steady: Some(STEADY_DELAY),
            tuning: Tuning::default(),
            recovery: None,
            last_episode: None,
            bunched: 0,
            calm: Duration::ZERO,
            was_episode: false,
            leaving: false,
            dry_start: false,
            stall_gap: None,
            stalls: 0,
            close_stalls: 0,
            last_stall: None,
            bunch: None,
            queue: VecDeque::new(),
            last_arrival: None,
            latest_epoch: None,
            last_sender: None,
            jitter_pairs: [None; 8],
            crossing_gap: false,
            rested: false,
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

    pub(crate) fn tuned(mut self, tuning: Tuning) -> Self {
        self.recovery = tuning.skip_after.map(super::motion_skip::Recovery::new);
        self.tuning = tuning;
        self
    }

    /// A proven gap permits looking ahead. Only expensive stretches can jump.
    pub(super) fn skip_due(&self, now: Instant) -> bool {
        self.recovery.as_ref().is_some_and(|s| s.queue_due(now))
    }

    pub(super) fn skip_consumed(&mut self, host: HostId, m: Motion, at: Instant) {
        if let Some(s) = &mut self.recovery {
            s.consumed(host, m, at);
            self.last_arrival = Some(at);
        }
    }

    pub(super) fn calls(&mut self) -> Option<&mut super::motion_skip::Calls> {
        self.recovery.as_mut().map(|s| &mut s.calls)
    }

    pub(super) fn skip_ordered(&mut self) {
        if let Some(s) = &mut self.recovery {
            s.ordered();
        }
    }

    pub(super) fn skip_barrier(&mut self) {
        if let Some(s) = &mut self.recovery {
            s.barrier();
        }
    }

    /// The head was just popped. The rest of the replay queue and the immediately
    /// available input prefix must describe one uninterrupted path. Return the
    /// number of following FIFO jobs covered, without taking a barrier.
    pub(super) fn skip_run(
        &mut self,
        now: Instant,
        base: Motion,
        room: super::motion_skip::Room,
        head: (HostId, Motion, super::Stamp),
        arrivals: impl Iterator<Item = Option<(Motion, Instant)>>,
    ) -> (Motion, super::Stamp, usize, usize) {
        let (host, motion, receipt) = head;
        if !self.skip_due(now) {
            return (motion, receipt, 0, 0);
        }
        let held = self.queue.iter().map(|(_, from, m, _)| (*from == host).then_some(*m));
        let Some(s) = self.recovery.as_mut() else { return (motion, receipt, 0, 0) };
        let n = s.stretch(now, base, room, std::iter::once(Some(motion)).chain(held), arrivals);
        if n <= self.queue.len() {
            return (motion, receipt, 0, 0);
        }
        let extra = n - self.queue.len() - 1;
        let mut latest = (motion, receipt);
        for (_, m, stamp) in self.flush_timed() {
            if let Some(old) = latest.1 {
                old.covered();
            }
            latest = (m, stamp);
        }
        if let Some(s) = &mut self.recovery {
            s.committed(now);
        }
        // The newest position has no outstanding playout debt. Do not let
        // the old session arm another delay behind the recovered endpoint.
        self.armed_until = None;
        self.stall_gap = None;
        self.bunched = 0;
        self.stalls = 0;
        self.close_stalls = 0;
        self.last_stall = None;
        self.last_episode = None;
        self.was_episode = false;
        self.motion_stall = None;
        self.idle_engaged = false;
        (latest.0, latest.1, extra, n - 1)
    }

    fn remembered(&self, at: Instant) -> bool {
        self.tuning.episode_memory.is_some_and(|memory| {
            self.last_episode.is_some_and(|prev| at.saturating_duration_since(prev) <= memory)
        })
    }

    /// Enough stalls in a row for an episode.
    fn in_chain(&self) -> bool {
        self.stalls >= self.tuning.episode_stalls
            || self.close_stalls >= self.tuning.episode_close_stalls
    }

    /// A keepalive from `from` arrived at `at`; `offset_us` is its arrival time minus the time
    /// the sender stamped on it, each on its own clock (the one-way delay plus a constant).
    /// Keepalives flow only while that computer sends nothing else, so they tell about the
    /// link exactly when motion cannot.
    pub(crate) fn link_sample(&mut self, from: HostId, at: Instant, offset_us: i64) {
        if let Some(s) = &mut self.recovery {
            s.keepalive(from, at);
        }
        self.record_link_delay(from, at, offset_us);
    }

    pub(super) fn record_link_delay(&mut self, from: HostId, at: Instant, offset_us: i64) {
        if !self.tuning.idle_evidence {
            return;
        }
        let i = match self.idle.iter().position(|(host, _)| *host == from) {
            Some(i) => i,
            None => {
                // A handful of peers at most; forget the one heard longest ago.
                if self.idle.len() >= 8 {
                    self.idle.remove(0);
                }
                self.idle.push((from, IdleLink::default()));
                self.idle.len() - 1
            }
        };
        self.idle[i].1.sample(at, offset_us);
    }

    /// The connection to `from` is new or gone: its keepalives so far tell nothing any more.
    pub(crate) fn forget_link(&mut self, from: HostId) {
        self.idle.retain(|(host, _)| *host != from);
        for slot in &mut self.jitter_pairs {
            if slot.is_some_and(|(host, _)| host == from) {
                *slot = None;
            }
        }
        if self.last_sender == Some(from) {
            self.last_sender = None;
        }
        // Epochs are local to a Space. Its successor can start at one.
        if self.idle.is_empty() {
            self.latest_epoch = None;
        }
    }

    /// Take over what the keepalives of `from`'s link showed while it carried no motion.
    fn adopt_idle_evidence(&mut self, from: HostId, at: Instant) {
        let Some((_, idle)) = self.idle.iter().find(|(host, _)| *host == from) else {
            return;
        };
        let (seen, calm) = (idle.session_seen(), idle.calm);
        // Two stalls close together were seen at rest: the session has begun.
        if let Some(seen) = seen.filter(|seen| self.last_stall.is_none_or(|prev| *seen > prev)) {
            if at.saturating_duration_since(seen) <= SESSION_IDLE {
                self.stalls = self.stalls.max(self.tuning.episode_stalls);
                self.last_stall = Some(seen);
                self.calm = Duration::ZERO;
                self.idle_engaged = true;
            }
        }
        // The link was then calm at rest for longer than a cycle of the radio: a session that
        // only keepalives have shown is over, and the same keepalives tell. One that motion
        // showed keeps its [`SESSION_IDLE`]: ending those at rest was measured and cost frozen
        // frames on the `bursts` shape, whose episodes pause for 2.5 s.
        let own = self.idle_engaged
            && self.motion_stall.is_none_or(|prev| at.saturating_duration_since(prev) > SESSION_IDLE);
        if own && calm.is_some_and(|calm| self.last_stall.is_some_and(|prev| calm > prev)) {
            self.calm = SESSION_IDLE;
        }
    }

    /// Accept a motion packet that arrived at `at`. Collect it with [`Self::pop_due`].
    #[cfg(test)]
    pub(crate) fn push(&mut self, from: HostId, motion: Motion, at: Instant) {
        self.push_timed(from, motion, at, None);
    }

    pub(crate) fn push_timed(&mut self, from: HostId, motion: Motion, at: Instant, receipt: super::Stamp) {
        if let Some(s) = &mut self.recovery {
            s.arrival(from, motion, at);
        }
        let Some(speed) = self.speed else {
            self.queue.push_back((at, from, motion, receipt));
            return;
        };
        let crossing = self.tuning.rest_guard && self.latest_epoch.is_none_or(|epoch| motion.epoch > epoch);
        if crossing {
            self.latest_epoch = Some(motion.epoch);
        }
        if self.tuning.idle_evidence {
            self.adopt_idle_evidence(from, at);
        }
        // Did ordinary delivery resume before this pair? A split backlog
        // arriving within half a stall gap is still evidence of an absence.
        let resumed = self.tuning.jitter_guard && self.last_arrival.zip(self.armed_until).is_some_and(|(prev, end)| {
            prev >= end - ARM_WINDOW + STALL_GAP / 2
        });
        let gap = self.last_arrival.map(|prev| at.saturating_duration_since(prev));
        self.last_arrival = Some(at);
        let armed = self.armed_until.is_some_and(|until| at <= until);
        match gap {
            Some(gap) if gap >= STALL_GAP => {
                self.armed_until = Some(at + ARM_WINDOW);
                self.stall_gap = Some(gap);
                // A crossing is no proof of a new session. Preserve the
                // single-stall playout and already established sessions.
                self.crossing_gap = crossing && !self.in_chain() && !self.remembered(at);
                // A keepalive was due less than a stall ago. The whole
                // gap cannot be a radio absence. Older evidence cost frames
                // on bursts, where the link can stall again during a rest.
                self.rested = self.tuning.rest_guard && self.idle.iter().any(|(host, link)| {
                    *host == from && link.punctual > 0 && link.due.is_some_and(|due| {
                        at.saturating_duration_since(due) < gap.min(EPISODE_STALL)
                    })
                });
            }
            // Learn the source's own rhythm from even delivery only.
            Some(gap) if !armed && self.queue.is_empty() && gap >= Duration::from_millis(2) => {
                self.natural = (self.natural * 3 + gap) / 4;
            }
            _ => {}
        }
        let close_pair = gap.is_some_and(|gap| gap < BUNCH_GAP);
        // A pair arriving on its own, or after delivery has resumed
        // at normal spacing, shows jitter independent of a backlog.
        // Judge this arrival using only evidence from earlier pairs.
        let jittery = self.tuning.jitter_guard && close_pair && self.jitter_pairs.iter().flatten().any(|&(host, prev)| {
            host == from && at.saturating_duration_since(prev) <= EPISODE_LINK
        });
        if self.tuning.jitter_guard && self.last_sender == Some(from) && close_pair && self.bunched == 0
            && (!armed || self.armed_until.is_some_and(|end| at > end - ARM_WINDOW + BUNCH_GAP))
        {
            // Replace this sender's mark, an empty slot, or the oldest of eight.
            let slot = self.jitter_pairs.iter().position(|entry| entry.is_some_and(|(host, _)| host == from))
                .or_else(|| self.jitter_pairs.iter().position(Option::is_none))
                .unwrap_or(self.jitter_pairs.len() - 1);
            self.jitter_pairs[..=slot].rotate_right(1);
            self.jitter_pairs[0] = Some((from, at));
        }
        if self.tuning.jitter_guard {
            self.last_sender = Some(from);
        }
        let bunched = armed && close_pair;
        // The first bunched packet after a delivery gap proves that the gap was a stall.
        // The gap is how long the bunch took to send, and so how long it takes to play out.
        let stall = if bunched { self.stall_gap } else { None };
        self.bunched = if bunched { self.bunched + 1 } else { 0 };
        // A chain can outlive the playout. Once calm has ended it, one
        // close pair after a rest should not bring the delay back.
        let chained = self.in_chain()
            && self
                .last_stall
                .is_some_and(|prev| at.saturating_duration_since(prev) <= EPISODE_LINK);
        // A punctual keepalive inside the gap proves the sender went idle.
        // A real 50 ms backlog at 125 Hz can still supply six packets.
        let need = if self.rested {
            5
        } else if !chained {
            self.tuning.episode_bunch
        } else if self.tuning.jitter_guard && (self.calm >= self.tuning.session_calm
            || (self.calm >= self.tuning.session_calm / 2 && (jittery || resumed))) {
            // Require one more packet only while pairs alone are ambiguous.
            2
        } else {
            1
        };
        let proven = if !self.crossing_gap && self.bunched >= need {
            self.stall_gap.take()
        } else {
            None
        };
        if proven.is_some_and(|gap| gap >= EPISODE_STALL) {
            let linked = self
                .last_stall
                .is_some_and(|prev| at.saturating_duration_since(prev) <= EPISODE_LINK);
            self.stalls = if linked { self.stalls + 1 } else { 1 };
            let close = self
                .last_stall
                .is_some_and(|prev| at.saturating_duration_since(prev) <= EPISODE_CLOSE);
            self.close_stalls = if close { self.close_stalls + 1 } else { 1 };
            // A radio that had an episode a moment ago is having the next one.
            if self.remembered(at) {
                self.stalls = self.stalls.max(self.tuning.episode_stalls);
            }
            self.last_stall = Some(at);
            self.calm = Duration::ZERO;
            self.idle_engaged = false;
            self.motion_stall = Some(at);
            if let Some(gap) = proven.filter(|gap| *gap <= PHASE_STALL_MAX) {
                self.phase.observe(at - gap);
            }
        } else if let Some(gap) = gap.filter(|gap| *gap < EPISODE_STALL) {
            self.calm = (self.calm + gap).min(SESSION_IDLE);
        }
        let mut steady_delay = self.steady.unwrap_or(MAX_DELAY).min(MAX_DELAY);
        // With the radio's rhythm known the delay is at its peak only when an absence is due,
        // and in between it falls and rises again as fast as the slew allows.
        let phased = self.tuning.phase.filter(|_| self.steady.is_some()).and_then(|phase| {
            let due = self.phase.next_absence(at)?.saturating_duration_since(at);
            Some((phase.peak.saturating_sub(due * phase.slew_pct / 100).max(phase.floor.min(phase.peak)), phase))
        });
        if let Some((_, phase)) = phased {
            steady_delay = phase.peak.min(MAX_DELAY);
        }
        let since_stall = self.last_stall.map(|prev| at.saturating_duration_since(prev));
        let episode = self.steady.is_some()
            && self.in_chain()
            && match self.tuning.session_idle {
                Some(idle) => since_stall.is_some_and(|since| since <= idle) && self.calm < self.tuning.session_calm,
                None => since_stall.is_some_and(|since| since <= self.tuning.episode_quiet),
            };
        if episode {
            self.last_episode = Some(at);
            self.leaving = false;
        } else if std::mem::take(&mut self.was_episode) {
            self.leaving = self.tuning.exit_speed_pct.is_some();
        }
        self.was_episode = episode;
        // The session's delay is gone once the pointer has caught up, the hand pauses or a
        // stall comes.
        // Do not switch from the gentle exit to fast catch-up for a
        // pair that could not prove another stall.
        self.leaving &= (!bunched || (self.tuning.jitter_guard && self.bunched < need))
            && gap.is_some_and(|gap| gap < STALL_GAP);
        if !(episode && bunched) {
            self.bunch = None;
        }
        if std::mem::take(&mut self.dry_start) && bunched && self.queue.len() == 1 {
            // Not the start of a movement after all: the stall is over, show it at once.
            self.queue[0].0 = self.queue[0].0.min(at);
            self.last_release = Some(at);
        }
        let mut release = at;
        if self.tuning.session_idle.is_some()
            && episode
            && !bunched
            && self.queue.is_empty()
            && gap.is_none_or(|gap| gap >= EPISODE_STALL)
        {
            // A movement that starts inside a session starts as late as the playout runs, so
            // that the stall it is about to meet does not freeze it.
            release = at + phased.map_or(steady_delay, |(target, _)| target);
            self.dry_start = true;
        } else if !self.queue.is_empty() || bunched || self.leaving {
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
                    release = match phased {
                        Some((target, phase)) => (at + target)
                            .clamp(tail + spacing * (100 - phase.slew_pct) / 100, tail + spacing * (100 + phase.slew_pct) / 100),
                        None => tail + spacing,
                    };
                    release = release.min(at + steady_delay).max(at);
                }
            } else if let Some(pct) = self.tuning.exit_speed_pct.filter(|_| self.leaving) {
                // The session is over and a movement is under way: it goes on a little faster
                // than the hand until the pointer has caught up, with no leap.
                let tail = self.queue.back().map(|entry| entry.0).or(self.last_release).unwrap_or(at);
                let spacing = gap.filter(|gap| *gap < STALL_GAP).unwrap_or(self.natural);
                release = (tail + spacing * 100 / pct.max(100)).min(at + steady_delay).max(at);
                self.leaving = release > at;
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
        self.queue.push_back((release, from, motion, receipt));
        // A bunch can arrive out of order. Replay it in the order it was sent: the release
        // times stay where they are and the packets move between them.
        let mut i = self.queue.len() - 1;
        while i > 0 {
            let (older, newer) = (&self.queue[i - 1], &self.queue[i]);
            if older.1 != newer.1
                || older.2.epoch != newer.2.epoch
                || older.2.seq <= newer.2.seq
            {
                break;
            }
            let (first, second) = (older.0, newer.0);
            self.queue.swap(i - 1, i);
            self.queue[i - 1].0 = first;
            self.queue[i].0 = second;
            i -= 1;
        }
    }

    /// The next packet whose turn has come, oldest first.
    #[cfg(test)]
    pub(crate) fn pop_due(&mut self, now: Instant) -> Option<(HostId, Motion)> {
        self.pop_timed(now).map(|(from, m, _)| (from, m))
    }

    pub(crate) fn pop_timed(&mut self, now: Instant) -> Option<(HostId, Motion, super::Stamp)> {
        if self.queue.front()?.0 > now {
            return None;
        }
        self.queue.pop_front().map(|(_, from, motion, receipt)| (from, motion, receipt))
    }

    /// When the oldest held packet is due.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.queue.front().map(|entry| entry.0)
    }

    /// Everything still held, oldest first. The caller applies it at once.
    #[cfg(test)]
    pub(crate) fn flush(&mut self) -> impl Iterator<Item = (HostId, Motion)> + '_ {
        self.flush_timed().map(|(from, m, _)| (from, m))
    }

    pub(crate) fn flush_timed(&mut self) -> impl Iterator<Item = (HostId, Motion, super::Stamp)> + '_ {
        // The pointer is now where the newest packet put it: nothing is left to queue behind.
        self.last_release = None;
        self.bunch = None;
        self.dry_start = false;
        self.leaving = false;
        self.queue.drain(..).map(|(_, from, motion, receipt)| (from, motion, receipt))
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

    #[test]
    fn skip_switch_requires_exact_opt_in() {
        for value in ["ON", "On", "1", "true", "", "off", " on", "on "] {
            assert_eq!(parse_skip(Ok(value.into()), Ok("200".into())), None, "{value:?}");
        }
        assert_eq!(parse_skip(Err(VarError::NotPresent), Err(VarError::NotPresent)), None);
        assert_eq!(parse_skip(Err(VarError::NotUnicode(Default::default())), Ok("200".into())), None);
    }

    #[test]
    fn skip_switch_defaults_only_a_missing_bound_and_accepts_both_endpoints() {
        let enabled = |bound| parse_skip(Ok("on".into()), bound);
        assert_eq!(enabled(Err(VarError::NotPresent)), Some(Duration::from_millis(200)));
        assert_eq!(enabled(Err(VarError::NotUnicode(Default::default()))), None);
        for ms in [160, 375, 2000] {
            assert_eq!(enabled(Ok(ms.to_string())), Some(Duration::from_millis(ms)));
        }
        for bad in ["text", "", "159", "2001", "-1"] {
            assert_eq!(enabled(Ok(bad.into())), None, "{bad:?}");
        }
    }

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
    fn rests_off_selects_beta_four() {
        assert_eq!(Tuning::for_rests(Some("off")), Tuning {
            rest_guard: false, jitter_guard: false, ..Tuning::default()
        });
    }

    #[test]
    fn rests_round_one_preserves_pair_renewal() {
        assert_eq!(Tuning::for_rests(Some("round1")), Tuning {
            rest_guard: true, jitter_guard: false, ..Tuning::default()
        });
        assert_eq!(Tuning::for_rests(None), Tuning::default());
        assert_eq!(Tuning::for_rests(Some("round1")), Tuning::default());
        assert!(Tuning::for_rests(Some("round9")).jitter_guard);
    }

    fn active_replay(start: Instant) -> MotionReplay {
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED)).tuned(Tuning::for_rests(Some("round9")));
        replay.stalls = EPISODE_STALLS;
        replay.last_stall = Some(start);
        replay.push(HostId::from_u128(7), motion(1), start);
        replay
    }

    #[test]
    fn ambiguous_pair_after_long_rest_keeps_gentle_exit() {
        let start = Instant::now();
        let mut replay = active_replay(start);
        let mut times = (2_500_000..=2_910_000).step_by(10_000).collect::<Vec<_>>();
        times.extend([2_930_000, 2_940_000, 2_950_000, 2_960_000, 2_960_500]);
        let mut baseline = active_replay(start).tuned(Tuning::for_rests(Some("round1")));
        run(&mut baseline, start, &times);
        assert!(!baseline.leaving);
        run(&mut replay, start, &times);
        assert!(replay.leaving);
    }

    #[test]
    fn split_backlog_does_not_disqualify_itself() {
        let start = Instant::now();
        let mut replay = active_replay(start);
        // Test in the second half of calm, when an earlier mark would count.
        let mut times = (10_000..=250_000).step_by(10_000).collect::<Vec<_>>();
        times.extend([320_000, 322_000, 322_500]);
        run(&mut replay, start, &times);
        assert_eq!(replay.last_stall, Some(start + Duration::from_micros(322_500)));
    }

    #[test]
    fn jitter_evidence_belongs_to_one_sender() {
        let start = Instant::now();
        let a = HostId::from_u128(7);
        let b = HostId::from_u128(8);
        let mut replay = active_replay(start);
        replay.push(b, motion(2), start + Duration::from_micros(500));
        assert!(replay.jitter_pairs.iter().all(Option::is_none));
        for (i, host) in [a, a, b, b].into_iter().enumerate() {
            replay.push(host, motion(i as u64 + 3), start + Duration::from_micros([3000, 3500, 6000, 6500][i]));
        }
        replay.forget_link(b);
        assert!(replay.jitter_pairs.iter().flatten().copied().eq([(a, start + Duration::from_micros(3500))]));
        for i in 10..20 {
            let host = HostId::from_u128(i);
            for offset in [0, 500] {
                replay.push(host, motion(i as u64), start + Duration::from_micros(i as u64 * 3000 + offset));
            }
        }
        assert_eq!(replay.jitter_pairs.iter().flatten().count(), 8);
        assert!(!replay.jitter_pairs.iter().flatten().any(|&(host, _)| host == a));
    }

    #[test]
    fn pause_baseline_has_both_guards_off() {
        simulate_pauses(false, false, true, 30);
    }

    fn simulate_pauses(guard: bool, crossing: bool, already_active: bool, idle_age: u64) -> bool {
        let tuning = Tuning::for_rests(if guard { None } else { Some("off") });
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED)).tuned(tuning);
        if !guard { assert_eq!(replay.tuning, Tuning::for_rests(Some("off"))); }
        let start = Instant::now();
        let host = HostId::from_u128(1);
        let mut seq = 0;
        // One real 80 ms stall, then short strokes after rests. A retry
        // bunches their first packets, despite the link being on time.
        for stroke in 0..24 {
            let at = start + Duration::from_millis(stroke * 300);
            if stroke > 2 && !crossing {
                replay.link_sample(host, at - Duration::from_millis(idle_age), 0);
            }
            let together = match stroke {
                0 => 1,
                1 => 24,
                2 if already_active => 24,
                2 => 1,
                _ if crossing => 6,
                _ if already_active => 2,
                _ => 4,
            };
            for i in 0..30 {
                let time = at + Duration::from_millis((i + 1_u64).saturating_sub(together) * 3);
                while replay.pop_due(time).is_some() {}
                seq += 1;
                let epoch = if crossing { stroke + 1 } else { 1 };
                replay.push(host, Motion { epoch, ..motion(seq) }, time);
                if replay.was_episode && (!already_active || stroke >= 12) {
                    return true;
                }
            }
            replay.flush().for_each(drop);
        }
        false
    }

    #[test]
    fn one_stall_then_pauses_do_not_start_a_session() {
        assert!(simulate_pauses(false, false, false, 30));
        assert!(!simulate_pauses(true, false, false, 30));
        // At 100 ms a second real absence may already have occurred.
        assert!(simulate_pauses(true, false, false, 100));
    }

    #[test]
    fn crossings_do_not_start_a_session() {
        assert!(simulate_pauses(false, true, false, 0));
        assert!(!simulate_pauses(true, true, false, 0));
    }

    #[test]
    fn pairs_after_rests_do_not_start_a_session_again() {
        assert!(simulate_pauses(false, false, true, 30));
        assert!(!simulate_pauses(true, false, true, 30));
    }

    #[test]
    fn late_keepalive_does_not_shorten_a_real_absence() {
        let start = Instant::now();
        let host = HostId::from_u128(7);
        for jitter in 12..=15 {
            let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
            replay.link_sample(host, start, 0);
            replay.push(host, motion(1), start + Duration::from_millis(10));
            // The sample due at 110 ms arrived 12 to 15 ms late. The
            // 60 ms absence ends with only four packets of a slow stroke.
            replay.link_sample(host, start + Duration::from_millis(110 + jitter), jitter as i64 * 1000);
            for seq in 2..=5 {
                replay.push(host, motion(seq), start + Duration::from_millis(170));
            }
            assert_eq!(replay.stalls, 1);
        }
    }

    #[test]
    fn forgotten_links_allow_a_new_space_to_restart_its_epochs() {
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let host = HostId::from_u128(7);
        let at = Instant::now();
        replay.push(host, Motion { epoch: 100, ..motion(1) }, at);
        replay.forget_link(host);
        replay.push(host, motion(1), at + Duration::from_secs(1));
        assert_eq!(replay.latest_epoch, Some(1));
    }

    fn active_session(start: Instant) -> MotionReplay {
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let mut arrivals = recurring_stalls(3);
        arrivals.retain(|&us| us < 700_000);
        run(&mut replay, start, &arrivals);
        assert!(replay.was_episode);
        replay.flush().for_each(drop);
        replay
    }

    #[test]
    fn alternating_senders_preserve_a_running_session() {
        let start = Instant::now();
        let mut replay = active_session(start);
        for seq in 0..20 {
            replay.push(HostId::from_u128(7 + u128::from(seq % 2)), motion(500 + seq),
                start + Duration::from_millis(800 + seq * 3));
            assert!(replay.was_episode);
        }
    }

    #[test]
    fn a_proven_session_survives_a_crossing_and_late_old_packet() {
        let start = Instant::now();
        let mut replay = active_session(start);
        let at = start + Duration::from_millis(850);
        let stalls = replay.stalls;
        for (n, epoch) in [2, 1, 2].into_iter().enumerate() {
            replay.push(HostId::from_u128(7), Motion { epoch, ..motion(n as u64 + 1) },
                at + Duration::from_millis(n as u64 * 3));
            assert!(replay.was_episode);
            assert_eq!(replay.stalls, stalls);
            assert_eq!(replay.latest_epoch, Some(2));
        }
        assert_eq!(replay.next_due(), Some(at + STEADY_DELAY));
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
        (0..(episode.end + 1_000_000) / 3_000)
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
        let second_stall_over = 300_000 + 135_000 + 80_000;
        let episode_over = 300_000 + 10 * 135_000;

        let mut catch_up = MotionReplay::new(Some(DEFAULT_SPEED)).steady(None);
        let before = run(&mut catch_up, start, &arrivals);
        // Catching up after every stall: the pointer stands still for most of each stall.
        assert!(longest_pause(&before, second_stall_over) >= 70_000);

        // A delay limit as long as the stalls hides them completely.
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED)).steady(Some(MAX_DELAY));
        let released = run(&mut replay, start, &arrivals);
        // The first stall is handled as before.
        let early = arrivals.iter().take_while(|at| **at < second_stall_over).count();
        assert_eq!(released[..early - 30], before[..early - 30]);
        // From the second stall on the pointer never stands still for a display frame.
        let pause = longest_pause(&released, second_stall_over);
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
        let pause = longest_pause(&released, second_stall_over);
        assert!(pause <= 80_000 - limit + 4_000, "longest pause {pause} us");
        assert!(released.windows(2).all(|w| w[0] <= w[1]), "order kept");
        let delay: Vec<u64> = released.iter().zip(&arrivals).map(|(out, at)| out - at).collect();
        let late = arrivals.iter().position(|at| *at >= second_stall_over).unwrap();
        assert!(delay[late..].iter().all(|d| *d <= limit), "never later than the limit");
        // Once motion has arrived evenly for longer than a cycle of the radio, the session is
        // over: the queue catches up and motion passes straight through again.
        let settled = arrivals.iter().position(|at| *at >= episode_over + 750_000).unwrap();
        assert!(delay[settled..].iter().all(|d| *d == 0), "{:?}", &delay[settled..]);
    }

    #[test]
    fn one_stall_or_stalls_far_apart_still_catch_up() {
        let start = Instant::now();
        let arrivals = recurring_stalls(1);
        let mut catch_up = MotionReplay::new(Some(DEFAULT_SPEED)).steady(None);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        assert_eq!(run(&mut replay, start, &arrivals), run(&mut catch_up, start, &arrivals));

        // Two stalls 1.4 s apart are caught up with one by one, as in 0.8.5.
        let apart: Vec<u64> = (0..1_000u64)
            .map(|i| {
                let sent = i * 3_000;
                let phase = sent % 1_400_000;
                if (450_000..550_000).contains(&phase) {
                    sent - phase + 550_000 + (phase - 450_000) / 3_000 * 20
                } else {
                    sent
                }
            })
            .collect();
        let mut catch_up = MotionReplay::new(Some(DEFAULT_SPEED)).steady(None);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        assert_eq!(run(&mut replay, start, &apart), run(&mut catch_up, start, &apart));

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

    /// Strokes of a 125 Hz hand with pauses of 120 ms, over a link that delivers the first
    /// `together` packets of every stroke at one instant (a retry or jitter held the first).
    fn strokes_that_start_with_packets_together(together: u64) -> Vec<u64> {
        (0..12u64)
            .flat_map(|stroke| {
                let from = stroke * 360_000;
                (0..30u64).map(move |i| {
                    let sent = from + i * 8_000;
                    if i < together { from + (together - 1) * 8_000 + i * 20 } else { sent }
                })
            })
            .collect()
    }

    #[test]
    fn a_pause_of_the_hand_before_packets_a_retry_pushed_together_is_not_a_stall() {
        let start = Instant::now();
        for together in [2, 3] {
            let arrivals = strokes_that_start_with_packets_together(together);
            let mut catch_up = MotionReplay::new(Some(DEFAULT_SPEED)).steady(None);
            let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
            let released = run(&mut replay, start, &arrivals);
            assert_eq!(released, run(&mut catch_up, start, &arrivals), "{together} together");
            let worst = released.iter().zip(&arrivals).map(|(out, at)| out - at).max().unwrap();
            assert!(worst <= 5_000, "{together} together: {worst} us late");

            // 0.8.5 took every such pause for a stall and from the third one ran late.
            let mut old = MotionReplay::new(Some(DEFAULT_SPEED)).tuned(Tuning::v0_8_5());
            let released = run(&mut old, start, &arrivals);
            let worst = released.iter().zip(&arrivals).map(|(out, at)| out - at).max().unwrap();
            assert!(worst >= 50_000, "{together} together: {worst} us late");
        }
    }

    #[test]
    fn the_first_stall_soon_after_an_episode_starts_the_next_one() {
        let start = Instant::now();
        // Four stalls, a calm break of `calm` microseconds, then four more.
        let rounds = |calm: u64| {
            let round = recurring_stalls(4);
            let shift = round.last().unwrap() + 3_000 + calm;
            let mut arrivals = round.clone();
            arrivals.extend(round.iter().map(|at| at + shift));
            (arrivals, shift + 300_000 + 80_000)
        };
        let longest_pause_between = |released: &[u64], from: u64, until: u64| {
            released
                .windows(2)
                .filter(|w| w[0] >= from && w[1] <= until)
                .map(|w| w[1] - w[0])
                .max()
                .unwrap()
        };
        // Within the memory the first stall of the second round is already played out evenly:
        // the pointer does not stand still through the second stall.
        let (arrivals, first_over) = rounds(4_000_000);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED)).steady(Some(MAX_DELAY));
        let released = run(&mut replay, start, &arrivals);
        let pause = longest_pause_between(&released, first_over, first_over + 135_000);
        assert!(pause < 16_000, "longest pause {pause} us");
        let mut old = MotionReplay::new(Some(DEFAULT_SPEED))
            .steady(Some(MAX_DELAY))
            .tuned(Tuning::v0_8_5());
        let released = run(&mut old, start, &arrivals);
        let pause = longest_pause_between(&released, first_over, first_over + 135_000);
        assert!(pause >= 50_000, "0.8.5 froze again: {pause} us");

        // Past the memory the second round starts like the first.
        let (arrivals, first_over) = rounds(12_000_000);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED)).steady(Some(MAX_DELAY));
        let released = run(&mut replay, start, &arrivals);
        let pause = longest_pause_between(&released, first_over, first_over + 135_000);
        assert!(pause >= 50_000, "longest pause {pause} us");
    }

    /// A hand at 3 ms per packet from `from` for `len`, over a radio that is away during
    /// `away` (start and length). Arrivals in send order.
    fn stroke(from: u64, len: u64, away: Option<(u64, u64)>) -> Vec<u64> {
        (0..len / 3_000)
            .map(|i| {
                let sent = from + i * 3_000;
                match away {
                    Some((start, hold)) if (start..start + hold).contains(&sent) => {
                        start + hold + (sent - start) / 3_000 * 20
                    }
                    _ => sent,
                }
            })
            .collect()
    }

    /// Three movements inside a session, each across one stall of 80 ms, with pauses of
    /// `pause` between them, then a movement that meets no stall.
    fn movements_in_a_session(pause: u64) -> (Vec<u64>, Vec<usize>) {
        let mut arrivals = Vec::new();
        let mut starts = Vec::new();
        let mut from = 0;
        for _ in 0..3 {
            starts.push(arrivals.len());
            arrivals.extend(stroke(from, 300_000, Some((from + 100_000, 80_000))));
            arrivals.extend(stroke(from + 300_000 + 55_000, 0, None));
            // A second stall right behind the first, as the measured radio has them.
            arrivals.extend(stroke(from + 300_000, 240_000, Some((from + 360_000, 80_000))));
            from += 540_000 + pause;
        }
        starts.push(arrivals.len());
        arrivals.extend(stroke(from, 1_500_000, None));
        (arrivals, starts)
    }

    #[test]
    fn a_movement_that_starts_inside_a_session_starts_late_and_does_not_freeze() {
        let start = Instant::now();
        let limit = STEADY_DELAY.as_micros() as u64;
        let (arrivals, starts) = movements_in_a_session(700_000);
        let third = starts[2];

        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run(&mut replay, start, &arrivals);
        assert!(released.windows(2).all(|w| w[0] <= w[1]), "order kept");
        let delay: Vec<u64> = released.iter().zip(&arrivals).map(|(out, at)| out - at).collect();
        // The third movement starts as late as the playout runs...
        assert_eq!(delay[third], limit);
        // (A bunch is timed from its second packet, some microseconds after its first.)
        assert!(delay[third..starts[3]].iter().all(|d| *d <= limit + 100), "never later than the limit");
        // ...so its stalls of 80 ms show as 20 ms without motion, not as 80.
        let pause = released[third..starts[3]].windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(pause <= 80_000 - limit + 4_000, "longest pause {pause} us");

        // 0.8.5 started every movement on time and froze it at its first stall.
        let mut old = MotionReplay::new(Some(DEFAULT_SPEED)).tuned(Tuning::v0_8_5());
        let released = run(&mut old, start, &arrivals);
        assert_eq!(released[third], arrivals[third]);
        let pause = released[third..starts[3]].windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(pause >= 75_000, "0.8.5 froze: {pause} us");
    }

    #[test]
    fn the_session_delay_goes_when_motion_arrives_evenly_or_the_hand_rests_long() {
        let start = Instant::now();
        let limit = STEADY_DELAY.as_micros() as u64;
        let (arrivals, starts) = movements_in_a_session(700_000);
        let calm = starts[3];
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run(&mut replay, start, &arrivals);
        let delay: Vec<u64> = released.iter().zip(&arrivals).map(|(out, at)| out - at).collect();
        // The movement after the session still starts late: nothing has told that it is over.
        assert_eq!(delay[calm], limit);
        // After 0.45 s of even motion since the last stall (0.1 s of it at the end of the
        // movement before) it is over. The pointer then gains on the hand by a quarter of its
        // speed, with no leap, and the delay is gone 0.3 s later and stays away.
        let over = arrivals[calm] + SESSION_CALM_SHORT.as_micros() as u64 - 100_000;
        let before = arrivals.iter().position(|at| *at >= over - 50_000).unwrap();
        assert_eq!(delay[before], limit, "even until then");
        let settled = arrivals.iter().position(|at| *at >= over + 310_000).unwrap();
        assert!(delay[settled..].iter().all(|d| *d == 0), "{:?}", &delay[settled..settled + 20]);
        let leaving = arrivals.iter().position(|at| *at >= over).unwrap();
        for (i, pair) in released[leaving - 1..settled].windows(2).enumerate() {
            let sent = arrivals[leaving + i] - arrivals[leaving + i - 1];
            let shown = pair[1] - pair[0];
            assert!(shown * 5 >= sent * 4 && shown <= sent, "packet {i}: sent {sent} us apart, shown {shown}");
        }

        // `SEAM_MOTION_EXIT=off`: 0.6 s, and what is held is caught up within 0.1 s.
        let mut old = MotionReplay::new(Some(DEFAULT_SPEED)).tuned(Tuning { session_calm: SESSION_CALM, exit_speed_pct: None, ..Tuning::default() });
        let released = run(&mut old, start, &arrivals);
        let delay: Vec<u64> = released.iter().zip(&arrivals).map(|(out, at)| out - at).collect();
        let over = arrivals[calm] + SESSION_CALM.as_micros() as u64 - 100_000;
        let before = arrivals.iter().position(|at| *at >= over - 50_000).unwrap();
        assert_eq!(delay[before], limit, "even until then");
        let settled = arrivals.iter().position(|at| *at >= over + 100_000).unwrap();
        assert!(delay[settled..].iter().all(|d| *d == 0), "{:?}", &delay[settled..settled + 20]);

        // A hand that rests longer than the session is believed to last starts on time.
        let (arrivals, starts) = movements_in_a_session(SESSION_IDLE.as_micros() as u64 + 500_000);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run(&mut replay, start, &arrivals);
        for first in &starts[1..] {
            assert_eq!(released[*first], arrivals[*first]);
        }
    }

    #[test]
    fn a_stall_while_the_session_delay_is_leaving_is_played_out_as_before() {
        let start = Instant::now();
        let limit = STEADY_DELAY.as_micros() as u64;
        // A session of stalls of 80 ms, 0.5 s of even motion, and one more stall.
        let mut arrivals: Vec<u64> = Vec::new();
        for i in 0..900u64 {
            let sent = i * 3_000;
            let phase = sent % 260_000;
            let away = phase < 80_000 && !(1_040_000..1_560_000).contains(&sent);
            arrivals.push(if away { sent - phase + 80_000 + phase / 3_000 * 20 } else { sent });
        }
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run(&mut replay, start, &arrivals);
        assert!(released.windows(2).all(|w| w[0] <= w[1]), "order kept");
        let delay: Vec<u64> = released.iter().zip(&arrivals).map(|(out, at)| out.saturating_sub(*at)).collect();
        assert!(delay.iter().all(|d| *d <= MAX_DELAY.as_micros() as u64 + 100), "never later than the limit");
        // The delay was on its way out when the stall came...
        let last_even = 1_559_000 / 3_000;
        assert!(delay[last_even] > 0 && delay[last_even] < limit, "{}", delay[last_even]);
        // ...and the stall after it meets the session's playout again: a pause of 20 ms, not 80.
        let next = 1_820_000 / 3_000;
        let pause = released[next - 10..next + 40].windows(2).map(|w| w[1] - w[0]).max().unwrap();
        assert!(pause <= 80_000 - limit + 4_000, "longest pause {pause} us");
    }

    #[test]
    fn the_first_packet_after_a_stall_is_not_held_as_the_start_of_a_movement() {
        let start = Instant::now();
        let host = HostId::from_u128(7);
        let (arrivals, starts) = movements_in_a_session(700_000);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let third = starts[2];
        let _ = run(&mut replay, start, &arrivals[..third]);
        // The session is on, the queue is empty, the hand has rested. Then a stall of 90 ms in
        // the middle of nothing ends: its packets arrive together. The first one is held for a
        // moment as a possible start of a movement, and released at once when the second shows
        // what it is.
        let at = |us: u64| start + Duration::from_micros(arrivals[third] + us);
        replay.push(host, motion(10_000), at(0));
        assert_eq!(replay.next_due(), Some(at(0) + STEADY_DELAY));
        replay.push(host, motion(10_001), at(20));
        assert_eq!(replay.next_due(), Some(at(20)));
        assert_eq!(replay.pop_due(at(20)).map(|(_, m)| m.seq), Some(10_000));
        // A click flushes a held start like anything else.
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let _ = run(&mut replay, start, &arrivals[..third]);
        replay.push(host, motion(10_000), at(0));
        assert_eq!(replay.flush().count(), 1);
        assert_eq!(replay.next_due(), None);
        // Nothing is left to pull forward: the next packet is timed as part of a bunch.
        replay.push(host, motion(10_001), at(20));
        assert!(replay.next_due().is_some_and(|due| due <= at(20) + STEADY_DELAY));
    }

    /// The keepalives of a computer at rest, one every 100 ms from `from` to `until`, over the
    /// measured radio: away for 80 ms at the start of every 260 ms while `session` lasts.
    /// Returns (arrival, offset) pairs; the sender's clock is 3 s behind.
    fn keepalives(from: u64, until: u64, session: std::ops::Range<u64>) -> Vec<(u64, i64)> {
        (from..until)
            .step_by(100_000)
            .map(|sent| {
                let phase = sent.saturating_sub(session.start) % 260_000;
                let held = if session.contains(&sent) && phase < 80_000 { 80_000 - phase } else { 0 };
                (sent + held + 2_000, (held + 2_000) as i64 + 3_000_000)
            })
            .collect()
    }

    /// Run `arrivals` (motion) with `samples` (keepalives) fed in between, in time order.
    fn run_with_keepalives(replay: &mut MotionReplay, start: Instant, arrivals: &[u64], samples: &[(u64, i64)]) -> Vec<u64> {
        let host = HostId::from_u128(7);
        let mut released = vec![0; arrivals.len()];
        let mut samples = samples.iter().peekable();
        for (i, us) in arrivals.iter().enumerate() {
            while let Some((at, offset)) = samples.next_if(|(at, _)| at <= us) {
                replay.link_sample(host, start + Duration::from_micros(*at), *offset);
            }
            let at = start + Duration::from_micros(*us);
            while let Some(due) = replay.next_due().filter(|due| *due <= at) {
                let (_, m) = replay.pop_due(due).unwrap();
                released[m.seq as usize - 1] = (due - start).as_micros() as u64;
            }
            replay.push(host, motion(i as u64 + 1), at);
        }
        while let Some(due) = replay.next_due() {
            let (_, m) = replay.pop_due(due).unwrap();
            released[m.seq as usize - 1] = (due - start).as_micros() as u64;
        }
        released
    }

    #[test]
    fn keepalives_at_rest_start_the_session_before_the_hand_moves() {
        let start = Instant::now();
        let limit = STEADY_DELAY.as_micros() as u64;
        // The session begins at 1 s while the hand rests. At 3 s a movement of 0.5 s starts and
        // meets the radio's absences: 80 ms at 3.08 s and at 3.34 s (the 260 ms rhythm).
        let samples = keepalives(0, 3_000_000, 1_000_000..9_000_000);
        let mut arrivals = stroke(3_000_000, 300_000, Some((3_080_000, 80_000)));
        arrivals.extend(stroke(3_300_000, 200_000, Some((3_340_000, 80_000))));
        let moving = |released: &[u64]| released.windows(2).map(|w| w[1] - w[0]).max().unwrap();

        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run_with_keepalives(&mut replay, start, &arrivals, &samples);
        assert_eq!(released[0], arrivals[0] + limit, "the movement starts as late as the playout runs");
        let pause = moving(&released);
        assert!(pause <= 80_000 - limit + 4_000, "longest pause {pause} us");

        // Without the keepalives (as before) only motion can show a stall: the movement starts
        // on time and stands still through both absences.
        let mut blind = MotionReplay::new(Some(DEFAULT_SPEED)).tuned(Tuning { idle_evidence: false, ..Tuning::default() });
        let released = run_with_keepalives(&mut blind, start, &arrivals, &samples);
        assert_eq!(released[0], arrivals[0]);
        assert!(moving(&released) >= 75_000, "{}", moving(&released));
    }

    #[test]
    fn calm_keepalives_end_a_session_that_only_keepalives_showed() {
        let start = Instant::now();
        // The session lasts from 1 s to 4 s, all of it at rest. The hand moves at 5.5 s, after
        // more than a second of punctual keepalives: on time.
        let samples = keepalives(0, 5_500_000, 1_000_000..4_000_000);
        let arrivals = stroke(5_500_000, 400_000, None);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        assert_eq!(run_with_keepalives(&mut replay, start, &arrivals, &samples), arrivals);
        // Half a second after the session's last absence that is not known yet: it starts late.
        let samples = keepalives(0, 4_400_000, 1_000_000..4_000_000);
        let arrivals = stroke(4_400_000, 400_000, None);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run_with_keepalives(&mut replay, start, &arrivals, &samples);
        assert_eq!(released[0], arrivals[0] + STEADY_DELAY.as_micros() as u64);
    }

    #[test]
    fn calm_keepalives_do_not_end_a_session_that_motion_showed() {
        let start = Instant::now();
        let limit = STEADY_DELAY.as_micros() as u64;
        // Three movements across stalls make a session; then two seconds of rest with punctual
        // keepalives; then a movement. It starts late, as it did before keepalives counted.
        let (mut arrivals, _) = movements_in_a_session(700_000);
        arrivals.truncate(arrivals.iter().position(|at| *at >= 3 * 1_240_000).unwrap());
        let rest_from = arrivals.last().unwrap() + 100_000;
        let samples = keepalives(rest_from, rest_from + 2_000_000, 0..0);
        let first = arrivals.len();
        arrivals.extend(stroke(rest_from + 2_000_000, 300_000, None));
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        let released = run_with_keepalives(&mut replay, start, &arrivals, &samples);
        assert_eq!(released[first], arrivals[first] + limit);
    }

    #[test]
    fn keepalives_that_are_only_jittered_or_late_once_start_nothing() {
        let start = Instant::now();
        let arrivals = stroke(3_000_000, 400_000, None);
        // Every keepalive 0 to 30 ms late; one of them 90 ms late; the peer's clock starting
        // again a minute ahead; two late ones that belong to one absence (100 ms apart).
        let jitter: Vec<(u64, i64)> =
            (0..30u64).map(|i| (i * 100_000 + i * 7_919 % 30_000, (i * 7_919 % 30_000) as i64)).collect();
        let mut once = keepalives(0, 3_000_000, 0..0);
        once[12].1 += 90_000;
        let mut restart = keepalives(0, 3_000_000, 0..0);
        for sample in &mut restart[15..] {
            sample.1 += 60_000_000;
        }
        let mut together = keepalives(0, 3_000_000, 0..0);
        together[12].1 += 95_000;
        together[13].1 += 45_000;
        for samples in [jitter, once, restart, together] {
            let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
            assert_eq!(run_with_keepalives(&mut replay, start, &arrivals, &samples), arrivals);
        }
        // A link that was forgotten (the connection is new) starts from nothing.
        let host = HostId::from_u128(7);
        let mut replay = MotionReplay::new(Some(DEFAULT_SPEED));
        for (at, offset) in keepalives(0, 3_000_000, 1_000_000..9_000_000) {
            replay.link_sample(host, start + Duration::from_micros(at), offset);
        }
        replay.forget_link(host);
        assert_eq!(run_with_keepalives(&mut replay, start, &arrivals, &[]), arrivals);
    }

    #[test]
    fn the_rhythm_of_the_stalls_is_learned_and_foretells_the_next_one() {
        let start = Instant::now();
        let at = |us: u64| start + Duration::from_micros(us);
        // Two absences in every 524 ms, at 0 and at 250 ms of it, each seen up to 3 ms off.
        let mut phase = Phase::new();
        let seen: Vec<u64> = (0..8u64).map(|n| n / 2 * 524_000 + n % 2 * 250_000 + n * 7 % 4 * 1_000).collect();
        for (n, begin) in seen.iter().enumerate() {
            assert_eq!(phase.next_absence(at(*begin)).is_some(), n >= 5, "sure from the fifth stall on: {n}");
            phase.observe(at(*begin));
        }
        assert!(phase.cycle.abs_diff(Duration::from_millis(524)) <= Duration::from_millis(2), "{:?}", phase.cycle);
        // Both places in the cycle are foretold, also after two seconds without a stall.
        for (now, due) in [(2_100_000u64, 2_096_000 + 250_000), (2_400_000, 5 * 524_000), (4_250_000, 8 * 524_000 + 250_000)] {
            let next = phase.next_absence(at(now)).unwrap();
            assert!(next.max(at(due)) - next.min(at(due)) <= Duration::from_millis(12), "at {now}: {:?}", next - start);
        }
        // Six seconds on nothing is foretold any more, and stalls without a rhythm never are.
        assert_eq!(phase.next_absence(at(10_000_000)), None);
        let mut phase = Phase::new();
        for begin in [0u64, 190_000, 470_000, 610_000, 930_000, 1_110_000, 1_480_000, 1_590_000] {
            phase.observe(at(begin));
            assert_eq!(phase.next_absence(at(begin + 50_000)), None, "{begin}");
        }
    }

    #[test]
    fn with_the_rhythm_known_the_delay_is_at_its_peak_when_an_absence_is_due() {
        let start = Instant::now();
        // A hand that never rests across a radio that is away for 80 ms of every 260.
        let arrivals: Vec<u64> = (0..2_000u64)
            .map(|i| {
                let sent = i * 3_000;
                let phase = sent % 260_000;
                if sent >= 520_000 && phase < 80_000 { sent - phase + 80_000 + phase / 3_000 * 20 } else { sent }
            })
            .collect();
        let delays = |tuning: Tuning| {
            let mut replay = MotionReplay::new(Some(DEFAULT_SPEED)).tuned(tuning);
            let released = run(&mut replay, start, &arrivals);
            assert!(released.windows(2).all(|w| w[0] <= w[1]), "order kept");
            // How late the last packet before each absence of the last three seconds is shown,
            // and the packet halfway between two absences.
            let late = |phase: u64| -> Vec<u64> {
                (0..arrivals.len())
                    .filter(|i| *i as u64 * 3_000 >= 3_000_000 && (*i as u64 * 3_000) % 260_000 == phase)
                    .map(|i| released[i] - i as u64 * 3_000)
                    .collect()
            };
            (late(258_000), late(171_000))
        };
        let flat = delays(Tuning::default());
        assert!(flat.0.iter().chain(&flat.1).all(|d| (58_000..=61_000).contains(d)), "{flat:?}");
        let trial = PhaseTuning { peak: MAX_DELAY, slew_pct: 20, floor: Duration::from_millis(50) };
        let (due, between) = delays(Tuning { phase: Some(trial), ..Tuning::default() });
        // 80 ms when the radio leaves: an absence of 80 ms passes without a pause...
        assert!(due.iter().all(|d| (76_000..=80_500).contains(d)), "{due:?}");
        // ...and less in between: 80 ms less a fifth of the 87 ms to go.
        assert!(between.iter().all(|d| (60_000..=66_000).contains(d)), "{between:?}");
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
    fn gauge_swaps_follow_payloads_instead_of_release_slots() {
        let g = std::sync::Arc::new(seam_net::gauges::Gauges::default());
        let start = Instant::now();
        let host = HostId::from_u128(7);
        let mut r = MotionReplay::new(Some(DEFAULT_SPEED));
        for (seq, us) in [(1, 0), (3, 100_000), (2, 100_020)] {
            let at = start + Duration::from_micros(us);
            r.push_timed(host, motion(seq), at, Some(g.receive(at)));
        }
        for (seq, us) in [(1, 0), (2, 100_020), (3, 100_000)] {
            let (_, m, receipt) = r.pop_timed(r.next_due().unwrap()).unwrap();
            assert_eq!(m.seq, seq);
            assert_eq!(receipt.unwrap().received_at(), start + Duration::from_micros(us));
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
