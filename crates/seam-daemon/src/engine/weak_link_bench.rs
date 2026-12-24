//! Test only: a repeatable measurement of pointer and key delivery over weak links.
//!
//! Everything runs in virtual time, so two runs give the same numbers to the last digit and a
//! change to the replay can be compared with what was there before on the very same packets.
//! A scripted hand (aimed strokes with pauses, clicks, and typing in between) goes through
//!
//! 1. a model of the sender: cumulative motion, one pending sample, paced as `seam-net` paces it;
//! 2. a model of the link: motion as datagrams that can be held, delayed or lost, keys and
//!    buttons as an ordered stream that is never lost but waits for a retransmission;
//! 3. the real [`MotionReplay`], driven the way `inject_thread_loop` drives it.
//!
//! What it reports per profile: how late each pointer report was shown, what a 60 Hz screen
//! shows of the pointer (frames that stood still in the middle of a movement while motion was
//! owed, frames that moved more than twice the fastest of the hand's last ten frames),
//! where the pointer ended, and how late keys and buttons were, in order and complete.
//!
//! The link that counts is `awdl`, measured on hardware. The others guard against a gain there
//! that costs somewhere else.
//!
//! What it leaves out: the engine around the replay (covered by `seam-cli bench` with the same
//! profile names, in real time), reordering, and everything a real radio does that these shapes
//! do not describe. The numbers are simulated.

use std::time::{Duration, Instant};

use seam_proto::{HostId, Motion};

use super::motion_replay::{MotionReplay, Tuning};
use crate::link_profile::{awdl_ready, burst_ready, BURST_AWAY_US, BURST_BACK_US};

const FRAME_US: u64 = 16_667;
const RUN_US: u64 = 11_500_000;
/// A session of the measured link: 13 s, the common length, with calm before and after.
const AWDL_SESSION_US: std::ops::Range<u64> = 2_000_000..15_000_000;
const AWDL_RUN_US: u64 = 20_000_000;

fn noise(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e3779b97f4a7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

/// A uniform number in `0..n`, the same for the same `(seed, lane, ordinal)`.
fn pick(seed: u64, lane: u64, ordinal: u64, n: u64) -> u64 {
    noise(noise(seed ^ (lane << 56)) ^ ordinal) % n.max(1)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Profile {
    /// The control: 0.3 ms, nothing held, nothing lost.
    Clean,
    /// The link measured on hardware on 2026-12-13, the primary weak link: one session of
    /// 13 s in which the radio leaves twice per 0.52 s for 60 to 100 ms, calm before and
    /// after. Nothing lost.
    Awdl,
    /// The same session with one of its rare bad stretches: for 3 s the radio leaves once per
    /// cycle for 200 to 420 ms.
    AwdlLong,
    /// The episode measured on hardware: holds of 60 to 95 ms (one of 250 ms) for 3 s of
    /// every 5.5 s, both lanes at once, nothing lost.
    Bursts,
    /// Single bad seconds, as the hardware log has about once a minute: one second of holds
    /// of 60 to 95 ms, and later one second that starts with a hold of 260 ms.
    BadSecond,
    /// Plain Wi-Fi loss: this share of datagrams is lost, three times as many arrive 3 to 15 ms
    /// late after a retry, and a lost stream segment waits 200 ms for its retransmission.
    Loss(u64),
    /// Every packet is 0 to 30 ms late, in order.
    Jitter,
    /// 40 to 43 ms each way.
    Slow,
    /// Like `W2` of `seam-cli bench`: two holds of 100 ms, 1.4 s apart, in every 5 s; packets
    /// 0 to 30 ms late for 100 ms of every 400 ms; 2% of datagrams lost.
    TwoStalls,
    /// The measured session with a second network path beside the radio, as the multipath
    /// prototype (`SEAM_MULTIPATH=1`) uses one: every packet travels both ways and the first
    /// copy counts. Not one of [`PROFILES`]: it describes a second link, not other rules.
    AwdlBeside(Second),
    /// The measured session on a radio that keeps its rhythm less well: every absence begins up
    /// to this many milliseconds early or late. Not one of [`PROFILES`]: nothing measured says
    /// how well a real radio keeps it.
    AwdlLoose(u64),
    /// The absences of the measured session with no rhythm at all: each begins anywhere in its
    /// 260 ms. What a playout that trusts a rhythm must not get worse on.
    AwdlRandom,
}

/// The second path of [`Profile::AwdlBeside`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Second {
    /// Another address on the same radio: away at the same moments.
    SameRadio,
    /// A cable: 0.3 ms, nothing held, nothing lost.
    Cable,
    /// Mild Wi-Fi on another radio: 2 to 12 ms, 0.5% of datagrams lost.
    MildWifi,
}

pub(crate) const PROFILES: [Profile; 11] = [
    Profile::Clean,
    Profile::Awdl,
    Profile::AwdlLong,
    Profile::Bursts,
    Profile::BadSecond,
    Profile::Loss(1),
    Profile::Loss(3),
    Profile::Loss(8),
    Profile::Jitter,
    Profile::Slow,
    Profile::TwoStalls,
];

impl Profile {
    pub(crate) fn name(self) -> String {
        match self {
            Self::Clean => "clean".into(),
            Self::Awdl => "awdl".into(),
            Self::AwdlLong => "awdl-long".into(),
            Self::Bursts => "bursts".into(),
            Self::BadSecond => "bad-second".into(),
            Self::Loss(p) => format!("loss-{p}%"),
            Self::Jitter => "jitter".into(),
            Self::Slow => "slow".into(),
            Self::TwoStalls => "two-stalls".into(),
            Self::AwdlBeside(second) => format!("awdl + {second:?}"),
            Self::AwdlLoose(ms) => format!("awdl ±{ms}"),
            Self::AwdlRandom => "awdl-rand".into(),
        }
    }

    /// How long the hand works.
    fn run_us(self) -> u64 {
        match self {
            Self::Awdl | Self::AwdlLong | Self::AwdlBeside(_) | Self::AwdlLoose(_) | Self::AwdlRandom => AWDL_RUN_US,
            _ => RUN_US,
        }
    }

    /// When the radio lets through what it was handed at `at_us`.
    fn radio_ready(self, start: Instant, at_us: u64) -> u64 {
        match self {
            Self::Awdl | Self::AwdlLong => {
                let long = if self == Self::AwdlLong { 8_000_000..11_000_000 } else { 0..0 };
                let at = start + Duration::from_micros(at_us);
                awdl_ready(start, at, &AWDL_SESSION_US, &long).duration_since(start).as_micros() as u64
            }
            Self::AwdlLoose(_) | Self::AwdlRandom => {
                if !AWDL_SESSION_US.contains(&at_us) {
                    return at_us;
                }
                // The absence of each 260 ms, moved: by the looseness, or to anywhere in it.
                let slot = |n: u64| {
                    let away = crate::link_profile::AWDL_AWAY_US[(n % 8) as usize];
                    let from = match self {
                        Self::AwdlLoose(ms) => (30_000 + pick(0xa3d1, 21, n, 2 * ms * 1000 + 1)).saturating_sub(ms * 1000),
                        _ => pick(0xa3d1, 22, n, 160_000),
                    };
                    let begin = AWDL_SESSION_US.start + n * 260_000 + from;
                    begin..(begin + away).min(AWDL_SESSION_US.end)
                };
                let n = (at_us - AWDL_SESSION_US.start) / 260_000;
                match [n.saturating_sub(1), n].into_iter().map(slot).find(|away| away.contains(&at_us)) {
                    Some(away) => away.end,
                    None => at_us,
                }
            }
            Self::Bursts => {
                let at = start + Duration::from_micros(at_us);
                burst_ready(start, at).duration_since(start).as_micros() as u64
            }
            Self::BadSecond => {
                // (start of the bad second, first hold): holds and pauses follow the measured
                // pattern until the second is over.
                for (second, first) in [(2_000_000u64, BURST_AWAY_US[0]), (7_000_000, 260_000)] {
                    if !(second..second + 1_000_000).contains(&at_us) {
                        continue;
                    }
                    let mut away_from = second + 100_000;
                    for dwell in 0.. {
                        let away = if dwell == 0 { first } else { BURST_AWAY_US[dwell % 8] };
                        let back = (away_from + away).min(second + 1_000_000);
                        if at_us < away_from {
                            return at_us;
                        }
                        if at_us < back {
                            return back;
                        }
                        away_from = back + BURST_BACK_US;
                        if away_from >= second + 1_000_000 {
                            break;
                        }
                    }
                }
                at_us
            }
            Self::TwoStalls => {
                let phase = at_us % 5_000_000;
                match [450_000u64, 1_850_000].into_iter().find(|from| (*from..*from + 100_000).contains(&phase)) {
                    Some(from) => at_us - phase + from + 100_000,
                    None => at_us,
                }
            }
            _ => at_us,
        }
    }

    /// When a packet sent at `sent_us` arrives, or `None` when it is lost. `stream` is the
    /// ordered lane of keys and buttons: nothing is lost there, a lost segment arrives after
    /// its retransmission.
    fn delivery(self, start: Instant, seed: u64, stream: bool, ordinal: u64, sent_us: u64) -> Option<u64> {
        let lane = u64::from(stream);
        let ready = self.radio_ready(start, sent_us);
        Some(match self {
            Self::AwdlBeside(second) => {
                // The first copy counts. Keys and buttons stay on the stream of the first path
                // and also travel as datagrams over the second, so they are never lost.
                let first = Self::Awdl.delivery(start, seed, stream, ordinal, sent_us)?;
                let other = match second {
                    Second::SameRadio => first,
                    Second::Cable => sent_us + 300,
                    Second::MildWifi if pick(seed, lane + 6, ordinal, 1000) < 5 => first,
                    Second::MildWifi => sent_us + 2_000 + pick(seed, lane + 8, ordinal, 10_001),
                };
                first.min(other)
            }
            Self::Clean => ready + 300,
            Self::Awdl | Self::AwdlLong | Self::Bursts | Self::BadSecond | Self::AwdlLoose(_) | Self::AwdlRandom => ready + 2_000,
            Self::Loss(percent) => {
                let lost = pick(seed, lane, ordinal, 100) < percent;
                let retried = pick(seed, lane + 2, ordinal, 100) < 3 * percent;
                let retry = if retried { 3_000 + pick(seed, lane + 4, ordinal, 12_001) } else { 0 };
                match (lost, stream) {
                    (true, false) => return None,
                    (true, true) => ready + 2_000 + retry + 200_000,
                    (false, _) => ready + 2_000 + retry,
                }
            }
            Self::Jitter => ready + 2_000 + pick(seed, lane, ordinal, 30_001),
            Self::Slow => ready + 40_000 + pick(seed, lane, ordinal, 3_001),
            Self::TwoStalls => {
                let late = if sent_us % 400_000 < 100_000 { pick(seed, lane, ordinal, 30_001) } else { 0 };
                match (pick(seed, lane + 2, ordinal, 100) < 2, stream) {
                    (true, false) => return None,
                    (true, true) => ready + late + 200_000,
                    (false, _) => ready + late,
                }
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Device {
    Mouse1000,
    Mouse125,
    Mouse40,
    Trackpad,
}

pub(crate) const DEVICES: [Device; 3] = [Device::Mouse1000, Device::Mouse125, Device::Trackpad];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Capture {
    Move(f64),
    /// A key or button transition: its number in the order it was made.
    Press(u32),
}

/// What the hand does in one run: aimed strokes (fast in the middle, slow at both ends) with
/// pauses, a click after most strokes, a drag with the button held, and bursts of typing.
fn hand_script(device: Device, seed: u64, run_us: u64, rests: bool) -> Vec<(u64, Capture)> {
    let report_us = match device {
        Device::Mouse1000 => 1_000,
        Device::Mouse125 => 8_000,
        Device::Mouse40 => 25_000,
        Device::Trackpad => 8_333,
    };
    let grid = |v: f64| match device {
        Device::Trackpad => (v * 8.0).round() / 8.0,
        _ => v.round(),
    };
    let mut out = Vec::new();
    let mut presses = 0u32;
    let mut press = |out: &mut Vec<(u64, Capture)>, at: u64| {
        out.push((at, Capture::Press(presses)));
        presses += 1;
    };
    let mut t = 150_000u64;
    let mut stroke = 0u64;
    while t < run_us - 2_500_000 {
        let distance = [140.0, 520.0, 60.0, 900.0, 260.0, 35.0, 420.0][(stroke % 7) as usize]
            * if stroke.is_multiple_of(2) { 1.0 } else { -1.0 };
        let duration = [320_000, 480_000, 220_000, 600_000, 380_000, 180_000, 450_000][(stroke % 7) as usize]
            + pick(seed, 10, stroke, 60_000);
        let dragging = stroke % 7 == 3;
        if dragging {
            press(&mut out, t - 40_000);
        }
        let mut sent = 0.0;
        let reports = duration / report_us;
        for i in 1..=reports {
            let tau = i as f64 / reports as f64;
            // The minimum-jerk profile of an aimed movement.
            let done = distance * (10.0 * tau.powi(3) - 15.0 * tau.powi(4) + 6.0 * tau.powi(5));
            let target = if i == reports { distance } else { grid(done) };
            if target != sent {
                out.push((t + i * report_us, Capture::Move(target - sent)));
                sent = target;
            }
        }
        t += duration;
        if dragging {
            press(&mut out, t + 30_000);
            t += 30_000;
        } else if stroke % 7 != 5 {
            // A click: down as the pointer comes to rest, up 70 to 110 ms later.
            let down = t + 40_000 + pick(seed, 11, stroke, 50_000);
            press(&mut out, down);
            press(&mut out, down + 70_000 + pick(seed, 12, stroke, 40_000));
            t = down;
        }
        t += 150_000 + pick(seed, 13, stroke, 200_000);
        if stroke % 3 == 2 {
            // A word: six keys at about eight a second, each held 60 to 100 ms, so that one
            // goes down before the previous one is up now and then.
            for key in 0..6 {
                let down = t + key * 120_000 + pick(seed, 14, stroke * 8 + key, 30_000);
                press(&mut out, down);
                press(&mut out, down + 60_000 + pick(seed, 15, stroke * 8 + key, 40_000));
            }
            t += 6 * 120_000 + 200_000;
        }
        if rests && stroke % 4 == 1 {
            // Reading, thinking: the hand lies still for one to four and a half seconds.
            t += 1_000_000 + pick(seed, 16, stroke, 3_500_000);
        }
        stroke += 1;
    }
    out.sort_by_key(|(at, capture)| (*at, matches!(capture, Capture::Press(_))));
    // Presses keep the order they were made in even when two fall on one instant.
    let mut order = 0;
    for (_, capture) in &mut out {
        if let Capture::Press(n) = capture {
            *n = order;
            order += 1;
        }
    }
    out
}

/// What arrives at the controlled computer.
#[derive(Debug, Clone, Copy)]
enum Arrival {
    Motion(Motion),
    /// A key or button with the motion checkpoint it carries.
    Press(u32, Motion),
    /// A keepalive, stamped with the sender's clock (microseconds).
    Keepalive(u64),
}

/// The sender of `seam-net`: motion is cumulative, one sample waits at a time, and it leaves
/// 2 ms after the previous one (3 ms from a source faster than 400 Hz) but never waits longer
/// than 2 ms. Keys and buttons leave at once on the stream, with the motion sent so far.
fn send(device: Device, script: &[(u64, Capture)]) -> Vec<(u64, Arrival)> {
    let pace = if device == Device::Mouse1000 { 3_000 } else { 2_000 };
    let mut out = Vec::new();
    let (mut seq, mut cum) = (0u64, 0.0f64);
    let mut pending: Option<u64> = None;
    let mut last_tx: Option<u64> = None;
    let motion = |seq, cum| Motion { epoch: 1, seq, cum_dx: cum, cum_dy: 0.0 };
    let due = |oldest: u64, last_tx: Option<u64>| {
        last_tx.map_or(oldest, |prev| (prev + pace).min(oldest + 2_000).max(oldest))
    };
    for (i, (at, capture)) in script.iter().enumerate() {
        match capture {
            Capture::Move(dx) => {
                seq += 1;
                cum += dx;
                pending.get_or_insert(*at);
            }
            Capture::Press(n) => out.push((*at, Arrival::Press(*n, motion(seq, cum)))),
        }
        // The pending sample leaves when its time comes, before the next capture or after it.
        let next = script.get(i + 1).map_or(u64::MAX, |(at, _)| *at);
        if let Some(oldest) = pending {
            let tx = due(oldest, last_tx).max(*at);
            if tx < next {
                out.push((tx, Arrival::Motion(motion(seq, cum))));
                last_tx = Some(tx);
                pending = None;
            }
        }
    }
    // One keepalive for every 100 ms in which no datagram left, as `seam-net` sends them.
    let sent: Vec<u64> = out.iter().filter(|(_, what)| matches!(what, Arrival::Motion(_))).map(|(at, _)| *at).collect();
    let end = script.last().map_or(0, |(at, _)| *at) + 3_000_000;
    let mut last = 0u64;
    for next in sent.into_iter().chain([end]) {
        while last + 100_000 <= next {
            last += 100_000;
            out.push((last, Arrival::Keepalive(last + SENDER_CLOCK_US)));
        }
        last = next;
    }
    out.sort_by_key(|(at, _)| *at);
    out
}

/// The sender's clock is this far ahead of the receiver's: the replay must not care.
const SENDER_CLOCK_US: u64 = 7_000_000;

#[derive(Debug, Clone, Default)]
pub(crate) struct Outcome {
    /// How late each pointer report was shown, microseconds, sorted.
    pub pointer_delay_us: Vec<u64>,
    pub frames: u64,
    pub frozen_frames: u64,
    pub jump_frames: u64,
    pub longest_freeze_ms: f64,
    pub frame_error_rms: f64,
    /// Unevenness: per 60 Hz frame, what the pointer moved minus what the hand moved in a frame
    /// from the position the pointer showed (so a constant delay costs nothing, a freeze costs the
    /// hand's whole speed, a catch-up or a slowed playout the difference). Units per frame,
    /// absolute, sorted.
    pub velocity_error: Vec<f64>,
    /// Frozen frames by where they fall: the first second of the `awdl` session, the rest of it,
    /// and outside it (zero on other profiles).
    pub frozen_by_part: [u64; 3],
    /// How late the pointer reports made after the `awdl` session were shown (empty on other
    /// profiles): the tail of the session's delay on a link that is fine again. Microseconds.
    pub delay_after_us: Vec<u64>,
    /// Largest distance between the hand and the pointer 250 ms after a stroke ended.
    pub rest_error: f64,
    /// Distance between the hand and the pointer at the end of the run.
    pub end_error: f64,
    /// How late each key and button was, microseconds, sorted.
    pub press_delay_us: Vec<u64>,
    pub presses_in_order: bool,
    pub presses_complete: bool,
    pub held_packets: u64,
}

pub(crate) fn percentile(sorted: &[u64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((sorted.len() as f64 * p).ceil() as usize).clamp(1, sorted.len());
    sorted[rank - 1] as f64 / 1000.0
}

/// The replay under measurement.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Setup {
    pub speed: Option<u32>,
    pub steady: Option<Duration>,
    pub tuning: Tuning,
    /// For comparison: an ideal playout that knows when the session is on and shows every
    /// motion packet of it this long after it was sent. No receiver can know that.
    pub oracle: Option<Duration>,
    /// The hand rests for one to four and a half seconds after every fourth stroke.
    pub rests: bool,
    pub crossings: bool,
    pub keepalive_jitter: bool,
    pub motion_jitter_us: u64,
}

impl From<Tuning> for Setup {
    fn from(tuning: Tuning) -> Self {
        Self { speed: Some(super::motion_replay::DEFAULT_SPEED), steady: Some(super::motion_replay::STEADY_DELAY), tuning, oracle: None, rests: false, crossings: false, keepalive_jitter: false, motion_jitter_us: 0 }
    }
}

/// One run: `device` over `profile` with the replay set up by `setup`.
pub(crate) fn run(profile: Profile, device: Device, seed: u64, setup: impl Into<Setup>) -> Outcome {
    let setup = setup.into();
    let start = Instant::now();
    let at = |us: u64| start + Duration::from_micros(us);
    let script = hand_script(device, seed, profile.run_us(), setup.rests);
    let mut sent = send(device, &script);
    if setup.crossings {
        // Cross during the first inter-stroke pause after each second.
        // Keep global sequence and distance for the bench's wide desktop.
        let (mut epoch, mut last_cross, mut previous) = (1, 0, 0);
        for (time, packet) in &mut sent {
            if let Arrival::Motion(m) = packet {
                if *time - last_cross >= 1_000_000 && *time - previous >= 100_000 {
                    epoch += 1;
                    last_cross = *time;
                }
                previous = *time;
                m.epoch = epoch;
            }
        }
        assert!(epoch > 2);
    }

    // The link. Each lane delivers in the order it was sent.
    let mut arrivals: Vec<(u64, u64, Arrival)> = Vec::new();
    let (mut datagrams, mut segments, mut keepalives) = (0u64, 0u64, 0u64);
    let (mut last_datagram, mut last_segment) = (0u64, 0u64);
    for (order, (sent_us, what)) in sent.iter().enumerate() {
        if matches!(what, Arrival::Keepalive(_)) {
            // A datagram of its own kind: its own numbers, so that the motion and the keys meet
            // the very same link with and without it.
            keepalives += 1;
            if let Some(arrived) = profile.delivery(start, seed ^ 0x6b61, false, keepalives, *sent_us) {
                // Leave a clean baseline before the radio starts leaving.
                let jitter = if setup.keepalive_jitter && AWDL_SESSION_US.contains(sent_us) {
                    12_000 + pick(seed, 17, keepalives, 3_001)
                } else {
                    0
                };
                arrivals.push((arrived + jitter, order as u64, *what));
            }
            continue;
        }
        let stream = matches!(what, Arrival::Press(..));
        let (ordinal, last) = if stream {
            segments += 1;
            (segments, &mut last_segment)
        } else {
            datagrams += 1;
            (datagrams, &mut last_datagram)
        };
        if let Some(mut arrived) = profile.delivery(start, seed, stream, ordinal, *sent_us) {
            if let (Some(delay), false) = (setup.oracle, stream) {
                if AWDL_SESSION_US.contains(sent_us) {
                    arrived = arrived.max(sent_us + 2_000 + delay.as_micros() as u64);
                }
            }
            // A further interval of jitter on one motion packet in ten, before FIFO.
            if !stream && setup.motion_jitter_us != 0 && pick(seed, 43, ordinal, 10) == 0 {
                arrived += setup.motion_jitter_us;
            }
            *last = arrived.max(*last);
            arrivals.push((*last, order as u64, *what));
        }
    }
    arrivals.sort_by_key(|(at, order, _)| (*at, *order));

    // The controlled computer, as `inject_thread_loop` runs it.
    let host = HostId::from_u128(7);
    let mut replay = MotionReplay::new(setup.speed).steady(setup.steady).tuned(setup.tuning);
    let (mut last_seq, mut last_cum) = (0u64, 0.0f64);
    // (time, sequence number reached, pointer position)
    let mut shown: Vec<(u64, u64, f64)> = vec![(0, 0, 0.0)];
    let mut presses: Vec<(u32, u64)> = Vec::new();
    let mut held = 0;
    let mut apply = |shown: &mut Vec<(u64, u64, f64)>, when: u64, m: Motion| {
        if m.seq > last_seq {
            last_seq = m.seq;
            last_cum = m.cum_dx;
            shown.push((when, last_seq, last_cum));
        }
    };
    let us = |when: Instant| when.duration_since(start).as_micros() as u64;
    for (arrived, _, what) in &arrivals {
        while let Some(due) = replay.next_due().filter(|due| *due <= at(*arrived)) {
            let (_, m) = replay.pop_due(due).expect("due motion");
            apply(&mut shown, us(due), m);
        }
        match *what {
            Arrival::Motion(m) => {
                replay.push(host, m, at(*arrived));
                held += replay.take_stats().0;
                while let Some((_, m)) = replay.pop_due(at(*arrived)) {
                    apply(&mut shown, *arrived, m);
                }
            }
            Arrival::Keepalive(stamp) => replay.link_sample(host, at(*arrived), *arrived as i64 - stamp as i64),
            Arrival::Press(n, checkpoint) => {
                // Clicks and keys find the pointer where the motion left it.
                let flushed: Vec<_> = replay.flush().collect();
                for (_, m) in flushed {
                    apply(&mut shown, *arrived, m);
                }
                apply(&mut shown, *arrived, checkpoint);
                presses.push((n, *arrived));
            }
        }
    }
    while let Some(due) = replay.next_due() {
        let (_, m) = replay.pop_due(due).expect("due motion");
        apply(&mut shown, us(due), m);
    }

    // The hand: (time, sequence number, position) per report.
    let mut hand: Vec<(u64, u64, f64)> = Vec::new();
    let mut made: Vec<(u32, u64)> = Vec::new();
    let (mut seq, mut cum) = (0u64, 0.0f64);
    for (at, capture) in &script {
        match capture {
            Capture::Move(dx) => {
                seq += 1;
                cum += dx;
                hand.push((*at, seq, cum));
            }
            Capture::Press(n) => made.push((*n, *at)),
        }
    }

    let mut outcome = Outcome { held_packets: held, ..Outcome::default() };
    // Pointer delay: when the pointer first showed a report or a later one.
    let mut next = 0;
    let mut unrepaired = 0;
    for (made_at, seq, _) in &hand {
        while next < shown.len() && shown[next].1 < *seq {
            next += 1;
        }
        match shown.get(next) {
            Some((when, _, _)) => {
                outcome.pointer_delay_us.push(when.saturating_sub(*made_at));
                if after_session(profile, *made_at) {
                    outcome.delay_after_us.push(when.saturating_sub(*made_at));
                }
            }
            None => unrepaired += 1,
        }
    }
    outcome.pointer_delay_us.sort_unstable();
    let position = |trace: &[(u64, u64, f64)], when: u64| {
        let i = trace.partition_point(|(at, _, _)| *at <= when);
        if i == 0 { 0.0 } else { trace[i - 1].2 }
    };
    outcome.end_error = (cum - shown.last().map_or(0.0, |s| s.2)).abs();
    debug_assert!(unrepaired == 0 || outcome.end_error > 0.0);

    // What a 60 Hz screen shows, averaged over four frame phases.
    let end = shown.last().map_or(0, |s| s.0).max(hand.last().map_or(0, |h| h.0)) + FRAME_US;
    let (mut frames, mut frozen, mut jumps, mut squares, mut longest) = (0u64, 0u64, 0u64, 0.0f64, 0u64);
    // The hand between two reports: a straight line while it moves, at rest across a pause.
    let report_us = hand.windows(2).map(|w| w[1].0 - w[0].0).min().unwrap_or(1_000);
    let hand_at = |when: u64| {
        let i = hand.partition_point(|(at, _, _)| *at <= when);
        match (i.checked_sub(1).map(|i| hand[i]), hand.get(i)) {
            (None, _) => 0.0,
            (Some(prev), Some(next)) if next.0 - prev.0 <= report_us * 5 / 2 => {
                prev.2 + (next.2 - prev.2) * (when - prev.0) as f64 / (next.0 - prev.0) as f64
            }
            (Some(prev), _) => prev.2,
        }
    };
    let shown_seq = |when: u64| {
        let i = shown.partition_point(|(at, _, _)| *at <= when);
        if i == 0 { 0 } else { shown[i - 1].1 }
    };
    let session = matches!(profile, Profile::Awdl | Profile::AwdlLong | Profile::AwdlLoose(_) | Profile::AwdlRandom);
    for phase in 0..4 {
        let mut edge = phase * FRAME_US / 4;
        let mut run = 0u64;
        // The pointer has begun to follow this movement: standing still before that is the
        // delay of the link, reported as delay, not a freeze.
        let mut following = false;
        // Hand movement of the last frames, newest last: a jump is judged against the fastest.
        let mut recent = [0.0f64; 10];
        while edge < end {
            let next_edge = edge + FRAME_US;
            let moved = position(&shown, next_edge) - position(&shown, edge);
            let captured = position(&hand, next_edge) - position(&hand, edge);
            let owed = position(&hand, next_edge) - position(&shown, next_edge);
            recent.rotate_left(1);
            recent[9] = captured.abs();
            let fastest = recent.iter().fold(0.0f64, |m, v| m.max(*v));
            if captured != 0.0 || owed != 0.0 || moved != 0.0 {
                frames += 1;
                squares += (moved - captured).powi(2);
                following |= moved != 0.0;
                // Unevenness. Where the pointer stands, the hand stood at `since`; a pointer that
                // is merely late moves in this frame what the hand moved in the frame after that.
                let at_seq = shown_seq(edge);
                let behind = hand.get(at_seq as usize).is_some_and(|next| next.0 <= edge);
                let expected = match hand.get((at_seq as usize).wrapping_sub(1)) {
                    Some((since, _, there)) if behind => hand_at(since + FRAME_US) - there,
                    _ => hand_at(next_edge) - hand_at(edge),
                };
                outcome.velocity_error.push((moved - expected).abs());
                if following && moved == 0.0 && (owed.abs() >= 2.0 || captured.abs() >= 2.0) {
                    if session {
                        let part = if !AWDL_SESSION_US.contains(&edge) {
                            2
                        } else {
                            usize::from(edge >= AWDL_SESSION_US.start + 1_000_000)
                        };
                        outcome.frozen_by_part[part] += 1;
                    }
                    frozen += 1;
                    run += 1;
                    longest = longest.max(run);
                } else {
                    run = 0;
                }
                jumps += u64::from(moved.abs() > 2.0 * fastest + 2.0);
            } else {
                run = 0;
                following = false;
            }
            edge = next_edge;
        }
    }
    outcome.frames = frames / 4;
    outcome.frozen_frames = frozen / 4;
    outcome.jump_frames = jumps / 4;
    outcome.longest_freeze_ms = longest as f64 * FRAME_US as f64 / 1000.0;
    outcome.frame_error_rms = (squares / frames.max(1) as f64).sqrt();
    outcome.velocity_error.sort_by(f64::total_cmp);
    for part in &mut outcome.frozen_by_part {
        *part /= 4;
    }

    // Where the pointer is a quarter of a second after the hand came to rest.
    for pair in hand.windows(2) {
        let (rest_from, rest_until) = (pair[0].0, pair[1].0);
        if rest_until - rest_from > 300_000 {
            let when = rest_from + 250_000;
            let error = (position(&hand, when) - position(&shown, when)).abs();
            outcome.rest_error = outcome.rest_error.max(error);
        }
    }

    // Keys and buttons: all of them, in the order they were made.
    outcome.presses_complete = presses.len() == made.len();
    outcome.presses_in_order = presses.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1);
    for ((n, arrived), (m, made_at)) in presses.iter().zip(&made) {
        outcome.presses_in_order &= n == m;
        outcome.press_delay_us.push(arrived.saturating_sub(*made_at));
    }
    outcome.press_delay_us.sort_unstable();
    outcome
}

/// Whether a report made at `at` was made after the session of a profile that has one.
fn after_session(profile: Profile, at: u64) -> bool {
    matches!(profile, Profile::Awdl | Profile::AwdlLong | Profile::AwdlLoose(_) | Profile::AwdlRandom)
        && at >= AWDL_SESSION_US.end
}

/// The same measurement over `seeds`, added up.
pub(crate) fn measure(
    profile: Profile,
    device: Device,
    seeds: std::ops::Range<u64>,
    setup: impl Into<Setup>,
) -> Outcome {
    measure_recorded(profile, device, seeds, setup.into(), |_, _| {})
}

fn measure_recorded(
    profile: Profile,
    device: Device,
    seeds: std::ops::Range<u64>,
    setup: Setup,
    mut record: impl FnMut(usize, &Outcome),
) -> Outcome {
    let mut sum = Outcome { presses_in_order: true, presses_complete: true, ..Outcome::default() };
    let rounds = seeds.end - seeds.start;
    let mut squares = 0.0;
    for (index, seed) in seeds.enumerate() {
        let one = run(profile, device, seed, setup);
        record(index, &one);
        sum.pointer_delay_us.extend(one.pointer_delay_us);
        sum.velocity_error.extend(one.velocity_error);
        sum.delay_after_us.extend(one.delay_after_us);
        for (all, part) in sum.frozen_by_part.iter_mut().zip(one.frozen_by_part) {
            *all += part;
        }
        sum.press_delay_us.extend(one.press_delay_us);
        sum.frames += one.frames;
        sum.frozen_frames += one.frozen_frames;
        sum.jump_frames += one.jump_frames;
        sum.longest_freeze_ms = sum.longest_freeze_ms.max(one.longest_freeze_ms);
        squares += one.frame_error_rms.powi(2);
        sum.rest_error = sum.rest_error.max(one.rest_error);
        sum.end_error = sum.end_error.max(one.end_error);
        sum.presses_in_order &= one.presses_in_order;
        sum.presses_complete &= one.presses_complete;
        sum.held_packets += one.held_packets;
    }
    sum.pointer_delay_us.sort_unstable();
    sum.velocity_error.sort_by(f64::total_cmp);
    sum.press_delay_us.sort_unstable();
    sum.frame_error_rms = (squares / rounds.max(1) as f64).sqrt();
    sum
}

impl Outcome {
    /// Root mean square of [`Self::velocity_error`], units per frame.
    pub(crate) fn unevenness(&self) -> f64 {
        let squares: f64 = self.velocity_error.iter().map(|e| e * e).sum();
        (squares / self.velocity_error.len().max(1) as f64).sqrt()
    }

    /// The share `p` of frames had a velocity error of this or less.
    pub(crate) fn unevenness_at(&self, p: f64) -> f64 {
        let n = self.velocity_error.len();
        if n == 0 {
            return 0.0;
        }
        self.velocity_error[((n as f64 * p).ceil() as usize).clamp(1, n) - 1]
    }
}

pub(crate) fn row(label: &str, o: &Outcome) -> String {
    let d = &o.pointer_delay_us;
    let k = &o.press_delay_us;
    format!(
        "{label:<34} pointer ms p50 {:>6.1} p95 {:>6.1} p99 {:>6.1} worst {:>6.1} | frames {:>5} frozen {:>4} jump {:>3} \
         longest freeze {:>5.0} ms, error rms {:>5.2}, uneven rms {:>5.2} p99 {:>5.1} | rest error {:>6.1} end {:>4.1} | keys ms p50 {:>5.1} p99 {:>6.1} \
         worst {:>6.1} {}",
        percentile(d, 0.50),
        percentile(d, 0.95),
        percentile(d, 0.99),
        d.last().map_or(0.0, |v| *v as f64 / 1000.0),
        o.frames,
        o.frozen_frames,
        o.jump_frames,
        o.longest_freeze_ms,
        o.frame_error_rms,
        o.unevenness(),
        o.unevenness_at(0.99),
        o.rest_error,
        o.end_error,
        percentile(k, 0.50),
        percentile(k, 0.99),
        k.last().map_or(0.0, |v| *v as f64 / 1000.0),
        if o.presses_in_order && o.presses_complete { "in order, complete" } else { "KEYS BROKEN" },
    )
}

const SEEDS: std::ops::Range<u64> = 1..9;

/// Prints the table behind the numbers in the work journal:
/// `cargo test -p seam-daemon --lib weak_link_bench -- --nocapture`.
#[test]
fn weak_link_bench_table_before_and_after() {
    for profile in PROFILES {
        for device in DEVICES {
            let label = format!("{} {device:?}", profile.name());
            let before = measure(profile, device, SEEDS, Tuning::v0_8_5());
            let after = measure(profile, device, SEEDS, Tuning::default());
            println!("{}", row(&format!("{label} 0.8.5"), &before));
            println!("{}", row(&format!("{label} now"), &after));
            for o in [&before, &after] {
                assert!(o.presses_in_order && o.presses_complete, "{label}: keys and buttons");
            }
            // The stream of keys and buttons never passes through the replay.
            assert_eq!(before.press_delay_us, after.press_delay_us, "{label}");
            // Nothing may get worse. Frozen frames: two of some 1700 is what one differently
            // timed stall moves either way.
            assert!(after.frozen_frames <= before.frozen_frames + 2, "{label}: frozen frames");
            assert!(after.longest_freeze_ms <= before.longest_freeze_ms, "{label}: longest freeze");
            // Jump frames: a click flushes what the playout still holds, and the playout now
            // holds something through a whole session. One frame in 200 is the price.
            assert!(after.jump_frames <= before.jump_frames + after.frames / 200, "{label}: jump frames");
            // Delay: the tail never grows. The median may: inside a session all motion is as
            // late as the playout limit, where 0.8.5 was late for about half of it.
            for p in [0.95, 0.99, 1.0] {
                let (was, is) = (percentile(&before.pointer_delay_us, p), percentile(&after.pointer_delay_us, p));
                // (A bad second seen from the start is played out late as a whole: 2 ms.)
                let slack = if profile == Profile::BadSecond { 2.0 } else { 1.0 };
                assert!(is <= was + slack, "{label}: delay at {p} was {was} ms, is {is} ms");
            }
            let limit = super::motion_replay::STEADY_DELAY.as_secs_f64() * 1000.0 + 5.0;
            let (was, is) = (percentile(&before.pointer_delay_us, 0.5), percentile(&after.pointer_delay_us, 0.5));
            assert!(is <= (was + 1.0).max(limit), "{label}: median delay was {was} ms, is {is} ms");
            if profile == Profile::BadSecond {
                // A bad second is a session of one second. Keepalives now show it while the hand
                // rests, so more of its motion is played out late and evenly: the median may
                // grow by a few milliseconds, and only together with fewer frozen frames.
                assert!(is <= was + 3.0, "{label}: median delay was {was} ms, is {is} ms");
                assert!(is <= was + 1.0 || after.frozen_frames < before.frozen_frames, "{label}: later and no steadier");
            } else if !matches!(profile, Profile::Awdl | Profile::AwdlLong | Profile::Bursts) {
                assert!(is <= was + 1.0, "{label}: median delay was {was} ms, is {is} ms");
            }
        }
    }
}

#[test]
fn a_clean_link_adds_nothing_and_ends_where_the_hand_ended() {
    for device in DEVICES {
        for tuning in [Tuning::v0_8_5(), Tuning::default()] {
            let o = measure(Profile::Clean, device, SEEDS, tuning);
            assert_eq!(o.held_packets, 0, "{device:?}: nothing is held on a clean link");
            assert_eq!((o.frozen_frames, o.jump_frames), (0, 0), "{device:?}");
            assert_eq!((o.end_error, o.rest_error), (0.0, 0.0), "{device:?}");
            // The sender's pacing and the link, nothing else.
            assert!(percentile(&o.pointer_delay_us, 1.0) <= 3.4, "{device:?}");
            assert!(o.presses_in_order && o.presses_complete);
            assert!(percentile(&o.press_delay_us, 1.0) <= 0.4, "{device:?}");
        }
    }
}

#[test]
fn no_profile_loses_or_reorders_a_key_and_only_loss_leaves_the_pointer_short() {
    for profile in PROFILES {
        for device in DEVICES {
            let o = measure(profile, device, SEEDS, Tuning::default());
            let label = format!("{} {device:?}", profile.name());
            assert!(o.presses_in_order && o.presses_complete, "{label}");
            // Every run ends with a click, whose checkpoint repairs a lost last datagram.
            assert_eq!(o.end_error, 0.0, "{label}");
            // (A click right after a hold of hundreds of milliseconds finds the pointer behind.)
            if !matches!(profile, Profile::Loss(_) | Profile::TwoStalls | Profile::AwdlLong) {
                assert!(o.rest_error <= 0.5, "{label}: {}", o.rest_error);
            }
        }
    }
}

#[test]
fn the_hand_script_has_fast_and_slow_strokes_clicks_a_drag_and_typing() {
    for device in DEVICES {
        let script = hand_script(device, 1, RUN_US, false);
        let moves: Vec<f64> = script
            .iter()
            .filter_map(|(_, c)| if let Capture::Move(dx) = c { Some(dx.abs()) } else { None })
            .collect();
        let presses = script.iter().filter(|(_, c)| matches!(c, Capture::Press(_))).count();
        assert!(moves.len() > 300 && presses >= 40, "{device:?}: {} moves, {presses} presses", moves.len());
        let fastest = moves.iter().fold(0.0f64, |m, v| m.max(*v));
        let per_second = fastest * match device {
            Device::Mouse1000 => 1000.0,
            Device::Mouse125 => 125.0,
            Device::Mouse40 => 40.0,
            Device::Trackpad => 120.0,
        };
        assert!((1500.0..4500.0).contains(&per_second), "{device:?}: peak {per_second} units/s");
        assert!(script.windows(2).all(|w| w[0].0 <= w[1].0));
        assert!(script.last().unwrap().0 < RUN_US);
    }
}

/// The session playout and the multipath prototype together (neither branch could test this):
/// with a second path the replay sees the first copy of every packet, so it sees fewer stalls
/// or none, and it must do no more than it does on the link it then sees.
#[test]
fn a_second_path_only_takes_stalls_away_from_the_session_playout() {
    for device in DEVICES {
        let alone = measure(Profile::Awdl, device, SEEDS, Tuning::default());
        let same = measure(Profile::AwdlBeside(Second::SameRadio), device, SEEDS, Tuning::default());
        let cable = measure(Profile::AwdlBeside(Second::Cable), device, SEEDS, Tuning::default());
        let wifi = measure(Profile::AwdlBeside(Second::MildWifi), device, SEEDS, Tuning::default());
        for (label, o) in [("alone", &alone), ("same radio", &same), ("cable", &cable), ("mild Wi-Fi", &wifi)] {
            println!("{}", row(&format!("awdl {device:?} {label}"), o));
            assert!(o.presses_in_order && o.presses_complete, "{device:?} {label}");
            assert_eq!(o.end_error, 0.0, "{device:?} {label}");
        }
        // A second address on the same radio changes nothing at all.
        assert_eq!(
            (&same.pointer_delay_us, &same.press_delay_us, same.frozen_frames, same.jump_frames, same.held_packets),
            (&alone.pointer_delay_us, &alone.press_delay_us, alone.frozen_frames, alone.jump_frames, alone.held_packets),
            "{device:?}"
        );
        // A cable: the replay never sees a stall, never holds a packet, and the session is
        // shown as a clean link is.
        assert_eq!((cable.held_packets, cable.frozen_frames, cable.jump_frames), (0, 0, 0), "{device:?}");
        assert!(percentile(&cable.pointer_delay_us, 1.0) <= 3.4, "{device:?}");
        assert!(percentile(&cable.press_delay_us, 1.0) <= 0.4, "{device:?}");
        // Mild Wi-Fi: fewer frozen frames and less delay at every percentile than the radio
        // alone, keys included; the playout is not kept late by stalls that no longer show.
        assert!(wifi.frozen_frames * 4 <= alone.frozen_frames, "{device:?}: {} against {}", wifi.frozen_frames, alone.frozen_frames);
        assert!(wifi.jump_frames <= alone.jump_frames, "{device:?}");
        for p in [0.5, 0.95, 0.99, 1.0] {
            let (one, two) = (percentile(&alone.pointer_delay_us, p), percentile(&wifi.pointer_delay_us, p));
            assert!(two <= one, "{device:?}: pointer delay at {p}: {one} ms alone, {two} ms with mild Wi-Fi");
            let (one, two) = (percentile(&alone.press_delay_us, p), percentile(&wifi.press_delay_us, p));
            assert!(two <= one, "{device:?}: key delay at {p}: {one} ms alone, {two} ms with mild Wi-Fi");
        }
    }
}

/// The measured link is the one that counts: inside a session the pointer freezes in a third
/// as many frames as with 0.8.5's rules, and an ideal playout of the same delay shows how much
/// is left.
#[test]
fn the_measured_session_freezes_a_third_as_often_as_with_the_rules_of_0_8_5() {
    for device in DEVICES {
        let before = measure(Profile::Awdl, device, SEEDS, Tuning::v0_8_5());
        let after = measure(Profile::Awdl, device, SEEDS, Tuning::default());
        let ideal = measure(
            Profile::Awdl,
            device,
            SEEDS,
            Setup { speed: None, oracle: Some(super::motion_replay::STEADY_DELAY), ..Setup::from(Tuning::default()) },
        );
        println!("{}", row(&format!("awdl {device:?} ideal playout"), &ideal));
        assert!(after.frozen_frames * 5 <= before.frozen_frames * 2, "{device:?}: {} → {}", before.frozen_frames, after.frozen_frames);
        assert!(ideal.frozen_frames <= after.frozen_frames, "{device:?}");
        assert!(after.frozen_frames <= ideal.frozen_frames * 2 + 10, "{device:?}: {} against {}", after.frozen_frames, ideal.frozen_frames);
    }
}

/// The paired table of an improvement round: every profile, the hand busy and with rests, the
/// candidates side by side on the same packets, the three devices together.
/// `cargo test -p seam-daemon --lib pointer_delay_round -- --ignored --nocapture`.
#[test]
#[ignore = "prints the table of an improvement round"]
fn pointer_delay_round() {
    let candidates = round_candidates();
    let names: Vec<&str> = candidates.iter().map(|(name, _)| *name).collect();
    println!("candidates: {}", names.join(" / "));
    let more = [Profile::AwdlLoose(10), Profile::AwdlLoose(25), Profile::AwdlRandom];
    for profile in PROFILES.into_iter().chain(more) {
        for rests in [false, true] {
            let outcomes: Vec<Vec<Outcome>> = candidates
                .iter()
                .map(|(_, setup)| DEVICES.iter().map(|device| measure(profile, *device, SEEDS, Setup { rests, ..*setup })).collect())
                .collect();
            let cell = |f: &dyn Fn(&[Outcome]) -> f64, digits: usize| {
                outcomes.iter().map(|o| format!("{:.*}", digits, f(o))).collect::<Vec<_>>().join(" / ")
            };
            let mean = |o: &[Outcome], f: &dyn Fn(&Outcome) -> f64| o.iter().map(f).sum::<f64>() / o.len() as f64;
            println!(
                "{:<10} {:<5} frozen {} | jump {} | uneven {} | p50 {} | p95 {} | worst {} | after {}",
                profile.name(),
                if rests { "rests" } else { "busy" },
                cell(&|o| o.iter().map(|o| o.frozen_frames as f64).sum(), 0),
                cell(&|o| o.iter().map(|o| o.jump_frames as f64).sum(), 0),
                cell(&|o| mean(o, &|o| o.unevenness()), 2),
                cell(&|o| mean(o, &|o| percentile(&o.pointer_delay_us, 0.5)), 1),
                cell(&|o| mean(o, &|o| percentile(&o.pointer_delay_us, 0.95)), 1),
                cell(&|o| mean(o, &|o| percentile(&o.pointer_delay_us, 1.0)), 0),
                cell(&|o| mean(o, &|o| o.delay_after_us.iter().sum::<u64>() as f64 / 1000.0 / o.delay_after_us.len().max(1) as f64), 1),
            );
        }
    }
}

#[test]
#[ignore = "paired jitter table over 72 seeds"]
fn recurring_absences_with_motion_jitter() {
    for profile in [Profile::Awdl, Profile::Bursts] {
        for (device, motion_jitter_us) in [
            (Device::Mouse1000, 3_000), // paced
            (Device::Mouse125, 8_000),
            (Device::Trackpad, 8_333),
            (Device::Mouse40, 25_000),
        ] {
            for rests in [false, true] {
                let hand = if rests { "rests" } else { "busy" };
                let label = format!("mixed {} {device:?} {hand}", profile.name());
                for (name, setup) in round_candidates() {
                    let outcome = measure(profile, device, SEEDS, Setup { rests, motion_jitter_us, ..setup });
                    println!("{}", row(&format!("{label} {name}"), &outcome));
                    assert!(outcome.presses_in_order && outcome.presses_complete);
                    assert_eq!(outcome.end_error, 0.0);
                }
                // Keep per-seed pairs, including exact ties, before rounding the pooled rows.
                let mut baseline = Vec::new();
                for (name, setup) in round_candidates() {
                    let setup = Setup { rests, motion_jitter_us, ..setup };
                    let mut delta = [(0.0, 0, 0, 0); 4];
                    let pooled = measure_recorded(profile, device, 104..168, setup, |index, o| {
                        assert!(o.presses_in_order && o.presses_complete);
                        assert_eq!(o.end_error, 0.0);
                        let values = [o.frozen_frames as f64, o.jump_frames as f64, o.frame_error_rms, o.unevenness()];
                        if name == "beta.4" {
                            baseline.push(values);
                            return;
                        }
                        for ((sum, better, equal, worse), (value, old)) in
                            delta.iter_mut().zip(values.into_iter().zip(baseline[index]))
                        {
                            *sum += value - old;
                            match value.total_cmp(&old) {
                                std::cmp::Ordering::Less => *better += 1,
                                std::cmp::Ordering::Equal => *equal += 1,
                                std::cmp::Ordering::Greater => *worse += 1,
                            }
                        }
                    });
                    println!("{}", row(&format!("fresh {label} {name}"), &pooled));
                    if name != "beta.4" {
                        let cells = delta.map(|(sum, b, e, w)| format!("{:.5} {b}/{e}/{w}", sum / 64.0));
                        println!("paired {label} {name} {}", cells.join(" | "));
                    }
                }
            }
        }
    }
}

#[test]
fn awdl_125_with_late_keepalives() {
    let jittered = |rest_guard| measure(Profile::Awdl, Device::Mouse125, SEEDS, Setup {
        keepalive_jitter: true,
        ..Setup::from(Tuning { rest_guard, jitter_guard: rest_guard, ..Tuning::default() })
    });
    let old = jittered(false);
    let new = jittered(true);
    println!("{}", row("jittered keepalives old", &old));
    println!("{}", row("jittered keepalives new", &new));
    assert_eq!(row("", &old), row("", &new));
}

#[test]
fn crossings_during_a_radio_session() {
    for profile in [Profile::Awdl, Profile::Bursts, Profile::Clean] {
        for device in DEVICES {
            let measure_crossings = |rest_guard| measure(profile, device, SEEDS, Setup {
                crossings: true,
                ..Setup::from(Tuning { rest_guard, jitter_guard: rest_guard, ..Tuning::default() })
            });
            let old = measure_crossings(false);
            let new = measure_crossings(true);
            let label = format!("cross {} {device:?}", profile.name());
            println!("{}", row(&format!("{label} old"), &old));
            println!("{}", row(&format!("{label} new"), &new));
            assert_eq!(row("", &old), row("", &new), "{label}");
        }
    }
}

/// What the current round compares.
fn round_candidates() -> Vec<(&'static str, Setup)> {
    let one = Tuning::for_rests(Some("round1"));
    let before = Tuning::for_rests(Some("off"));
    vec![("beta.4", before.into()), ("round1", one.into()), ("candidate", Tuning::for_rests(Some("round9")).into())]
}


/// Simulated: one stall of the sender, then ordinary driving (`Control`: gaps only, no stall).
/// Compare starting cold with a session that independent absences had already started.
#[derive(Clone, Copy, Debug)]
enum Trace { Cold, Active, Short, Control }

#[derive(Default)]
struct Playout {
    late: usize,
    delays: Vec<u64>,
    last_late: u64,
    frozen: usize,
    jumps: usize,
    worst: u64,
    sent: u64,
    shown: u64,
}

fn mac_drive(seed: u64, trace: Trace, tuning: Tuning) -> Playout {
    let mut replay = MotionReplay::new(Some(super::motion_replay::DEFAULT_SPEED)).tuned(tuning);
    let host = HostId::from_u128(7);
    let start = Instant::now();
    let at = |us| start + Duration::from_micros(us);
    let mut events = Vec::new();
    let mut hand = Vec::new();
    let mut previous = 0;
    let mut stroke = 0;
    let mut t = 0;
    const END: u64 = 1_000_000;
    // A unit-speed hand. Two absences only in the unscored prehistory
    // of the active case. Model the measured sender stall conservatively:
    // one pending sample, not a radio queue of many datagrams.
    while t < END + 23_000_000 {
        let pause = match trace {
            Trace::Control => 78_000 + pick(seed, 41, stroke, 4_001),
            _ => 50_000 + pick(seed, 41, stroke, 200_001),
        };
        let duration = match (stroke, trace) {
            (0, Trace::Short) => END + 50_000,
            (0, _) => END + 250_000,
            _ => 180_000 + pick(seed, 42, stroke, 300_001),
        };
        let until = t + duration;
        while t < until && t < END + 23_000_000 {
            let seq = hand.len() as u64 + 1;
            hand.push(t);
            let mut arrival = t;
            if matches!(trace, Trace::Active | Trace::Short) {
                for end in [350_000, 650_000] {
                    if (end - 70_000..end).contains(&t) { arrival = end; }
                }
            }
            if !matches!(trace, Trace::Control) && (END - 67_000..END).contains(&t) {
                t = END;
                continue;
            }
            // Some reports incur an extra packet interval of jitter. FIFO.
            if t > END && !matches!(trace, Trace::Control) && pick(seed, 43, seq, 10) == 0 {
                arrival += 7_500;
            }
            previous = arrival.max(previous + 20);
            events.push((previous, Some(seq)));
            t += 7_000 + pick(seed, 44, seq, 1001);
        }
        let mut ka = previous + 125_000 + pick(seed, 45, stroke, 50_001);
        t = if matches!(trace, Trace::Control) { previous + pause } else { t + pause };
        while ka < t {
            events.push((ka, None));
            ka += 125_000 + pick(seed, 46, ka, 50_001);
        }
        stroke += 1;
    }
    let mut releases = vec![0; hand.len()];
    let mut arrivals = vec![0; hand.len()];
    let mut collect = |replay: &mut MotionReplay, until| {
        while let Some(due) = replay.next_due().filter(|d| *d <= until) {
            let (_, m) = replay.pop_due(due).unwrap();
            assert_eq!(m.cum_dx, m.seq as f64);
            releases[m.seq as usize - 1] = (due - start).as_micros() as u64;
        }
    };
    for (time, seq) in events {
        collect(&mut replay, at(time));
        if let Some(seq) = seq {
            arrivals[seq as usize - 1] = time;
            replay.push(host, Motion { epoch: 1, seq, cum_dx: seq as f64, cum_dy: 0.0 }, at(time));
        } else {
            replay.link_sample(host, at(time), 0);
        }
    }
    collect(&mut replay, at(26_000_000));
    let mut out = Playout::default();
    let mut late = [false; 23];
    let mut frames = vec![0u64; 1600];
    for (i, (&arrival, &release)) in arrivals.iter().zip(&releases).enumerate() {
        if arrival == 0 { continue; }
        assert!(release >= arrival);
        let seq = i as u64 + 1;
        frames[(release / FRAME_US) as usize] += seq - out.shown;
        out.shown = seq;
        if (END..END + 23_000_000).contains(&arrival) {
            let delay = release - arrival;
            out.delays.push(delay);
            if delay >= 55_000 { late[((arrival - END) / 1_000_000) as usize] = true; }
            if delay > 8_000 { out.last_late = arrival - END; }
        }
    }
    out.sent = hand.len() as u64;
    assert_eq!(out.sent, out.shown);
    out.late = late.iter().filter(|&&s| s).count();
    out.delays.sort_unstable();
    for (n, &travel) in frames.iter().enumerate().skip((END / FRAME_US) as usize + 1) {
        let edge = n as u64 * FRAME_US;
        let left = hand.partition_point(|&t| t < edge);
        let right = hand.partition_point(|&t| t < edge + FRAME_US);
        if travel == 0 && right > left && left > 0 && edge - hand[left-1] < 10_000 { out.frozen += 1; }
        // At most three reports per frame. More than twice that is a jump.
        if travel > 6 { out.jumps += 1; }
        out.worst = out.worst.max(travel);
    }
    out
}

#[test]
fn mac_playout() {
    for trace in [Trace::Cold, Trace::Active, Trace::Short, Trace::Control] {
        // Seeds 104..168 were not used while choosing the rule.
        for seed in 0..168 {
            for (name, tuning) in round_candidates() {
                let o = mac_drive(seed, trace, tuning.tuning);
                println!("mac {trace:?} {seed} {name} late {} mean {:.2} p95 {:.2} last {:.1} frozen {} jumps {} worst {} in {} out {}",
                    o.late, o.delays.iter().sum::<u64>() as f64 / o.delays.len() as f64 / 1000.,
                    percentile(&o.delays, 0.95), o.last_late as f64 / 1000., o.frozen, o.jumps, o.worst, o.sent, o.shown);
                if matches!(trace, Trace::Cold | Trace::Control) { assert_eq!(o.late, 0); }
                if tuning.tuning.jitter_guard && matches!(trace, Trace::Short) {
                    // Empirical bound for this 50 ms stroke, including the next pause.
                    assert!(o.last_late <= 1_200_000, "late beyond 1.2 s at seed {seed}");
                }
                if tuning.tuning.jitter_guard && matches!(trace, Trace::Active) {
                    assert!(o.last_late <= 500_000, "late beyond half a second at seed {seed}");
                    assert_eq!(o.jumps, 0);
                }
            }
        }
    }
}
