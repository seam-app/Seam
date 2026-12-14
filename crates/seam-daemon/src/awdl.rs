//! Recognising AWDL sessions (Apple's peer-to-peer Wi-Fi: Handoff and Continuity, AirPlay
//! Receiver) as the cause of an unsteady link.
//!
//! While a session runs, the Mac's radio leaves the network's channel about four times a
//! second for 60 to 100 ms. Nothing is lost; everything to and from the Mac waits. Two kinds of
//! evidence are used, both from what Seam has anyway:
//!
//! * **The link's own timing, on either system.** Every heartbeat (four a second) and every
//!   idle keepalive (ten a second) is a timed delay sample. The absences come on a fixed grid of
//!   about 262 ms, so whether a sample is late depends on *when in that grid it was sent*. The
//!   samples are folded on every period from 256 to 268 ms; when the late ones and the punctual
//!   ones gather on opposite sides of the cycle, the link has the rhythm ([`LinkRhythm`]).
//!   Jitter, loss, a slow link or absences on another grid do not gather.
//! * **On a Mac, the `awdl0` sent-packet counter**, which rises when a session runs. It also
//!   rises now and then without one, so it counts only together with seconds in which this
//!   Mac's links were held up ([`AwdlWatch`]).
//!
//! Nothing here sends anything, and nothing here runs on an input path: the one-second link
//! tick calls it with numbers the network layer has already gathered.

use std::collections::{HashMap, VecDeque};

use seam_net::DelaySample;
use seam_proto::HostId;

use crate::types::LinkHint;

/// How far back the delay samples of a link are kept.
const WINDOW_US: u64 = 20_000_000;
/// A sample this far above the link's floor was held up; one this close to it was not. What
/// lies between is left out of the rhythm test. A calm link stays within a few milliseconds
/// (measured: round trips of 4.3 ms median, 9 ms p99).
const DELAYED_US: i64 = 20_000;
const CLEAN_US: i64 = 8_000;
/// A second looks like a radio absence when a sample waited this long and nothing was lost
/// in it or in the two seconds before. Measured absences: 60 to 100 ms (rarely 200 to 420 ms,
/// which are left out: a lost segment that is sent again takes that long too).
const ABSENT_MIN_US: i64 = 30_000;
const ABSENT_MAX_US: i64 = 130_000;
const ABSENT_NO_LOSS_US: u64 = 2_500_000;
/// Held-up samples no further apart than this belong to one episode. With heartbeats alone
/// (250 ms against a 262 ms grid) the late ones come in groups 5.4 s apart.
const EPISODE_GAP_US: u64 = 6_000_000;
/// The rhythm is judged only on an episode at least this long, with at least this many
/// held-up and this many punctual samples, and at most this many lost packets.
const MIN_SPAN_US: u64 = 3_000_000;
const MIN_EACH: usize = 10;
const MAX_LOST: u64 = 2;
/// The periods tried. 16 AWDL slots are 262.144 ms; the range leaves room for the 260 ms of
/// the bench profile and for what a real radio does. The step keeps the smear over a full
/// window under 10 ms.
const PERIOD_FROM_US: u64 = 256_000;
const PERIOD_TO_US: u64 = 268_000;
const PERIOD_STEP_US: u64 = 250;
/// How far apart the held-up and the punctual samples must lie on the cycle: the distance
/// between their mean directions (0 = mixed, 2 = opposite points). Absences of a quarter to a
/// half of the cycle give about 1.2. The distance must also be this many times larger, squared,
/// than what chance gives with so few samples (`exp(-16)` per period tried).
const MIN_CONTRAST: f64 = 0.8;
const CONFIDENCE: f64 = 16.0;
/// How long the hint stays after the last second in which a session was recognised, so that
/// it is still there when the user opens the popover after noticing the stutter.
pub(crate) const HINT_MEMORY_US: u64 = 300_000_000;
/// Seconds of this computer's own history kept for the counter rule.
const LOCAL_HISTORY: usize = 20;

/// The hint a peer's popover gets: the recognised cause while the user wants such tips,
/// otherwise the plain "unsteady" hint when its own rule gives one.
pub(crate) fn shown_hint(tips: bool, awdl: Option<LinkHint>, plain: Option<LinkHint>) -> Option<LinkHint> {
    awdl.filter(|_| tips).or(plain)
}

/// What one second of one link looked like.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct LinkVerdict {
    /// A sample of this second waited like a radio absence, and nothing was lost.
    pub absent_like: bool,
    /// The rhythm is there: the link is held up on the AWDL grid.
    pub rhythm: bool,
    /// The largest distance found, times 100 (0 to 200), and the period it was found at.
    /// Zero when there was too little to judge.
    pub contrast_pct: u16,
    pub period_us: u32,
}

/// The timed delay samples of one link and the test for the AWDL rhythm in them.
#[derive(Debug, Default)]
pub(crate) struct LinkRhythm {
    conn: u64,
    samples: VecDeque<DelaySample>,
    /// Packets lost per second, with the time of that second.
    lost: VecDeque<(u64, u64)>,
}

impl LinkRhythm {
    /// Feed the samples of one second and judge the link. `conn` is the connection generation:
    /// a new connection starts from nothing.
    pub(crate) fn feed(
        &mut self,
        now_us: u64,
        conn: u64,
        new: &[DelaySample],
        lost: u64,
    ) -> LinkVerdict {
        if conn != self.conn {
            *self = Self { conn, ..Self::default() };
        }
        let oldest = now_us.saturating_sub(WINDOW_US);
        self.samples.extend(new.iter().copied());
        self.samples.retain(|s| s.at_us >= oldest);
        self.lost.push_back((now_us, lost));
        self.lost.retain(|(at, _)| *at >= oldest);

        // The floor of each kind of sample: the delay of the link at its best in the window.
        let floor = |keepalive: bool| {
            self.samples.iter().filter(|s| s.keepalive == keepalive).map(|s| s.delay_us).min()
        };
        let floors = [floor(false), floor(true)];
        let excess = |s: &DelaySample| s.delay_us - floors[usize::from(s.keepalive)].unwrap_or(s.delay_us);
        let no_loss = self
            .lost
            .iter()
            .all(|(at, n)| *n == 0 || now_us.saturating_sub(*at) > ABSENT_NO_LOSS_US);
        let absent_like =
            no_loss && new.iter().any(|s| (ABSENT_MIN_US..=ABSENT_MAX_US).contains(&excess(s)));

        // Nearly every second of every link ends here: nothing was held up.
        if !self.samples.iter().any(|s| excess(s) >= DELAYED_US) {
            return LinkVerdict { absent_like, ..LinkVerdict::default() };
        }
        // When each sample was handed to the link: a heartbeat is stamped when sent, a
        // keepalive when it arrived, which is later by what it waited.
        let timed: Vec<(u64, i64)> = self
            .samples
            .iter()
            .map(|s| {
                let waited = excess(s);
                let sent = if s.keepalive { s.at_us.saturating_sub(waited.max(0) as u64) } else { s.at_us };
                (sent, waited)
            })
            .collect();
        let (contrast_pct, period_us, rhythm) = self.judge(now_us, &timed).unwrap_or_default();
        LinkVerdict { absent_like, rhythm, contrast_pct, period_us }
    }

    fn judge(&self, now_us: u64, timed: &[(u64, i64)]) -> Option<(u16, u32, bool)> {
        let mut delayed: Vec<u64> =
            timed.iter().filter(|(_, waited)| *waited >= DELAYED_US).map(|(sent, _)| *sent).collect();
        delayed.sort_unstable();
        // The episode: back from the latest held-up sample for as long as they keep coming.
        let last = *delayed.last()?;
        if now_us.saturating_sub(last) > EPISODE_GAP_US {
            return None;
        }
        let mut start = last;
        for sent in delayed.iter().rev() {
            if start - sent > EPISODE_GAP_US {
                break;
            }
            start = *sent;
        }
        if now_us.saturating_sub(start) < MIN_SPAN_US {
            return None;
        }
        let lost: u64 = self.lost.iter().filter(|(at, _)| *at >= start).map(|(_, n)| n).sum();
        if lost > MAX_LOST {
            return None;
        }
        delayed.retain(|sent| *sent >= start);
        let clean: Vec<u64> = timed
            .iter()
            .filter(|(sent, waited)| *sent >= start && *waited < CLEAN_US)
            .map(|(sent, _)| *sent)
            .collect();
        if delayed.len() < MIN_EACH || clean.len() < MIN_EACH {
            return None;
        }
        // The mean direction of a set of send times on a cycle of `period`.
        let direction = |times: &[u64], period: u64| {
            let (mut x, mut y) = (0.0f64, 0.0f64);
            for sent in times {
                let angle = ((sent - start) % period) as f64 / period as f64 * std::f64::consts::TAU;
                x += angle.cos();
                y += angle.sin();
            }
            (x / times.len() as f64, y / times.len() as f64)
        };
        let mut best = (0.0f64, PERIOD_FROM_US);
        let mut period = PERIOD_FROM_US;
        while period <= PERIOD_TO_US {
            let (late, punctual) = (direction(&delayed, period), direction(&clean, period));
            let contrast = (late.0 - punctual.0).hypot(late.1 - punctual.1);
            if contrast > best.0 {
                best = (contrast, period);
            }
            period += PERIOD_STEP_US;
        }
        // What chance alone gives: the squared distance of two random sets is about this.
        let noise = 1.0 / delayed.len() as f64 + 1.0 / clean.len() as f64;
        let rhythm = best.0 >= MIN_CONTRAST && best.0 * best.0 >= CONFIDENCE * noise;
        Some(((best.0 * 100.0).round() as u16, best.1 as u32, rhythm))
    }
}

/// One connected peer's second, as the link tick has it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LinkInput<'a> {
    pub host: HostId,
    pub conn: u64,
    pub peer_is_mac: bool,
    pub samples: &'a [DelaySample],
    /// UDP packets lost on this link in this second.
    pub lost: u64,
}

/// What goes into a link's row of `link-quality.tsv`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LinkAwdl {
    /// 0 = no session recognised in this second, 1 = by the rhythm of this link, whose other
    /// end is a Mac, 2 = by this Mac's own `awdl0` counter together with held-up seconds.
    pub session: u8,
    pub contrast_pct: u16,
    pub period_us: u32,
}

/// One second's result for every link.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AwdlReport {
    /// Packets this Mac sent on `awdl0` in this second (0 on other systems).
    pub tx_pkts: u64,
    pub links: HashMap<HostId, LinkAwdl>,
    /// The hint for every link that has one now or had one within [`HINT_MEMORY_US`].
    pub hints: HashMap<HostId, LinkHint>,
}

#[derive(Debug, Clone, Copy, Default)]
struct LocalSecond {
    /// The `awdl0` counter rose.
    rose: bool,
    /// A link of this computer was held up like a radio absence, or motion arrived in a bunch.
    disturbed: bool,
}

/// Decides, once a second, which links are disturbed by an AWDL session and on whose side.
#[derive(Debug, Default)]
pub(crate) struct AwdlWatch {
    links: HashMap<HostId, LinkRhythm>,
    last_tx: Option<u32>,
    seconds: VecDeque<LocalSecond>,
    local_session: bool,
    remembered: HashMap<HostId, (LinkHint, u64)>,
}

impl AwdlWatch {
    /// `local_tx` is this Mac's `awdl0` sent-packet counter (`None` on other systems);
    /// `motion_held` says whether motion arrived in a bunch after a stall in this second.
    pub(crate) fn update(
        &mut self,
        now_us: u64,
        local_tx: Option<u32>,
        motion_held: bool,
        links: &[LinkInput<'_>],
    ) -> AwdlReport {
        self.links.retain(|host, _| links.iter().any(|l| l.host == *host));
        self.remembered.retain(|host, _| links.iter().any(|l| l.host == *host));
        let verdicts: Vec<LinkVerdict> = links
            .iter()
            .map(|l| self.links.entry(l.host).or_default().feed(now_us, l.conn, l.samples, l.lost))
            .collect();

        // The first reading is only a baseline; the counter is 32 bits wide and wraps.
        let tx_pkts = match (self.last_tx, local_tx) {
            (Some(before), Some(now)) => u64::from(now.wrapping_sub(before)),
            _ => 0,
        };
        self.last_tx = local_tx;
        if self.seconds.len() == LOCAL_HISTORY {
            self.seconds.pop_front();
        }
        self.seconds.push_back(LocalSecond {
            rose: tx_pkts > 0,
            disturbed: motion_held || verdicts.iter().any(|v| v.absent_like),
        });
        let rhythm_somewhere = verdicts.iter().any(|v| v.rhythm);
        let started = local_tx.is_some() && self.local_session_starts(rhythm_somewhere);
        let still_disturbed = self.seconds.iter().rev().take(3).any(|s| s.disturbed);
        self.local_session = started || (self.local_session && still_disturbed);

        let mut report = AwdlReport { tx_pkts, ..AwdlReport::default() };
        for (link, verdict) in links.iter().zip(&verdicts) {
            let (session, hint) = if self.local_session {
                (2, Some(LinkHint::LocalAwdl))
            } else if verdict.rhythm && link.peer_is_mac {
                (1, Some(LinkHint::PeerAwdl))
            } else {
                (0, None)
            };
            if let Some(hint) = hint {
                self.remembered.insert(link.host, (hint, now_us));
            }
            report.links.insert(
                link.host,
                LinkAwdl { session, contrast_pct: verdict.contrast_pct, period_us: verdict.period_us },
            );
        }
        self.remembered.retain(|_, (_, seen)| now_us.saturating_sub(*seen) <= HINT_MEMORY_US);
        report.hints = self.remembered.iter().map(|(host, (hint, _))| (*host, *hint)).collect();
        report
    }

    /// Whether this Mac's counter and its links agree, in this second, that a session runs.
    fn local_session_starts(&self, rhythm_somewhere: bool) -> bool {
        let seconds: Vec<LocalSecond> = self.seconds.iter().copied().collect();
        let n = seconds.len();
        let disturbed = |range: std::ops::Range<usize>| seconds[range].iter().filter(|s| s.disturbed).count();
        let rose = |range: std::ops::Range<usize>| seconds[range].iter().filter(|s| s.rose).count();
        // A link has the rhythm and the counter moved while it built up.
        if rhythm_somewhere && rose(0..n) > 0 {
            return true;
        }
        // The counter rose in each of the last five seconds and the links were held up in
        // four of them: a session that was already running when the link came up.
        if n >= 5 && rose(n - 5..n) == 5 && disturbed(n - 5..n) >= 4 {
            return true;
        }
        // A start: calm, then held up in three of four seconds, with the counter rising in
        // two of the four seconds around the first of them.
        if n >= 8 && disturbed(n - 4..n) >= 3 {
            let first = (n - 4..n).find(|i| seconds[*i].disturbed).unwrap_or(n - 4);
            return disturbed(first - 4..first) <= 1 && rose(first - 1..(first + 3).min(n)) >= 2;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link_profile::{awdl_ready, AWDL_AWAY_US};
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    /// A small deterministic generator, so that every run sees the same links.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        /// Uniform in `0..n`.
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn chance(&mut self, permille: u64) -> bool {
            self.below(1000) < permille
        }
    }

    /// How long a packet handed to the link at `at_us` waits, and whether it is lost.
    type Link<'a> = &'a mut dyn FnMut(u64) -> (u64, bool);

    /// What Seam samples on one link, as the network layer delivers it: a heartbeat every
    /// 250 ms whose round trip is the link's delay plus what the request waited, and, when the
    /// other side is idle, a keepalive every 100 ms stamped on a clock of its own.
    struct Sampler {
        rng: Rng,
        keepalives: bool,
        /// The link's delay at its best, one way.
        one_way_us: u64,
        next_ping_us: u64,
        next_keepalive_us: u64,
    }

    impl Sampler {
        fn new(seed: u64, keepalives: bool) -> Self {
            let mut rng = Rng(seed | 1);
            // The two timers start anywhere against each other and against the radio.
            let (ping, keepalive) = (rng.below(250_000), rng.below(100_000));
            Self { rng, keepalives, one_way_us: 2_000, next_ping_us: ping, next_keepalive_us: keepalive }
        }

        /// The samples of the second that ends at `until_us`, and the packets lost in it.
        fn second(&mut self, until_us: u64, link: Link<'_>) -> (Vec<DelaySample>, u64) {
            // Everything handed to the link in this second, in time order: heartbeats (0),
            // keepalives (1) and, when the other side is busy, its motion or audio packets (2),
            // which carry no time but show loss.
            let mut sends = Vec::new();
            while self.next_ping_us < until_us {
                sends.push((self.next_ping_us, 0));
                // Timers wake a little late.
                self.next_ping_us += 250_000 + self.rng.below(1_500);
            }
            while self.next_keepalive_us < until_us {
                sends.push((self.next_keepalive_us, 1));
                self.next_keepalive_us += 100_000 + self.rng.below(1_500);
            }
            if !self.keepalives {
                sends.retain(|(_, kind)| *kind == 0);
                sends.extend((0..125u64).map(|i| (until_us - 1_000_000 + i * 8_000, 2)));
            }
            sends.sort_unstable();
            let (mut out, mut lost) = (Vec::new(), 0);
            for (sent, kind) in sends {
                let (waited, dropped) = link(sent);
                if kind == 0 {
                    // A lost segment of the control stream comes again about 200 ms later.
                    let retry = if dropped { 200_000 } else { 0 };
                    // The calm link itself varies by a few milliseconds.
                    let rtt = 2 * self.one_way_us + self.rng.below(3_000) + waited + retry;
                    out.push(DelaySample { at_us: sent, delay_us: rtt as i64, keepalive: false });
                } else if dropped {
                    lost += 1;
                } else if kind == 1 {
                    let arrived = sent + self.one_way_us + self.rng.below(1_500) + waited;
                    // The sender's clock started 1.234567 s after ours.
                    let delay = arrived as i64 - (sent as i64 - 1_234_567);
                    out.push(DelaySample { at_us: arrived, delay_us: delay, keepalive: true });
                }
            }
            out.sort_by_key(|s| s.at_us);
            (out, lost)
        }
    }

    /// The measured shape, from the one definition every bench shares (`link_profile`).
    fn measured(session: std::ops::Range<u64>) -> impl FnMut(u64) -> (u64, bool) {
        let start = Instant::now();
        move |at_us| {
            let at = start + Duration::from_micros(at_us);
            let ready = awdl_ready(start, at, &session, &(0..0));
            (ready.duration_since(at).as_micros() as u64, false)
        }
    }

    /// The same shape on a grid of any period: an absence at the start of every period.
    fn absences(session: std::ops::Range<u64>, period_us: u64) -> impl FnMut(u64) -> (u64, bool) {
        move |at_us| {
            if !session.contains(&at_us) {
                return (0, false);
            }
            let since = at_us - session.start;
            let away = AWDL_AWAY_US[(since / period_us) as usize % AWDL_AWAY_US.len()];
            ((away.saturating_sub(since % period_us)).min(session.end - at_us), false)
        }
    }

    const MAC: HostId = Uuid::from_u128(1);
    const SECOND: u64 = 1_000_000;

    /// Run one link for `seconds` and return, per second, the report for it.
    fn run(
        seconds: u64,
        sampler: &mut Sampler,
        link: Link<'_>,
        peer_is_mac: bool,
        mut local: impl FnMut(u64) -> (Option<u32>, bool),
    ) -> Vec<(LinkAwdl, Option<LinkHint>)> {
        let mut watch = AwdlWatch::default();
        (1..=seconds)
            .map(|s| {
                let (samples, lost) = sampler.second(s * SECOND, link);
                let (tx, held) = local(s);
                let input = LinkInput { host: MAC, conn: 1, peer_is_mac, samples: &samples, lost };
                let report = watch.update(s * SECOND, tx, held, &[input]);
                (report.links[&MAC], report.hints.get(&MAC).copied())
            })
            .collect()
    }

    fn windows_side(_: u64) -> (Option<u32>, bool) {
        (None, false)
    }

    /// The 27 sessions of the measurement: 16 started by Continuity (31 to 99 s) and 11 by
    /// the AirPlay Receiver advertiser (11 to 16 s).
    fn session_lengths() -> Vec<u64> {
        let continuity = (0..16).map(|i| 31 + i * 68 / 15);
        let airplay = (0..11).map(|i| 11 + i * 5 / 10);
        continuity.chain(airplay).collect()
    }

    /// Seconds from the start of the session to the first second that names it, per session.
    fn seconds_to_detect(keepalives: bool, period_us: Option<u64>, want: u8) -> Vec<Option<u64>> {
        session_lengths()
            .into_iter()
            .enumerate()
            .map(|(i, length)| {
                // Thirty calm seconds, the session, thirty calm seconds; the session starts
                // anywhere within a second.
                let from = 30 * SECOND + (i as u64 * 137_000) % SECOND;
                let session = from..from + length * SECOND;
                let mut sampler = Sampler::new(0x5EA4 + i as u64 * 7919, keepalives);
                let mut measured_link = measured(session.clone());
                let mut gridded = absences(session.clone(), period_us.unwrap_or(1));
                let link: Link<'_> = if period_us.is_some() { &mut gridded } else { &mut measured_link };
                // On the Mac the counter rises in every second of a session.
                let in_session = |s: u64| s * SECOND > session.start && (s - 1) * SECOND < session.end;
                let mut tx = 1000u32;
                let rows = run(60 + length, &mut sampler, link, true, |s| {
                    if want == 2 {
                        tx += u32::from(in_session(s)) * 9;
                        (Some(tx), false)
                    } else {
                        (None, false)
                    }
                });
                // Nothing before the session, and the hint outlives it.
                assert!(rows[..30].iter().all(|(row, hint)| row.session == 0 && hint.is_none()), "session {i}");
                let found = rows.iter().position(|(row, _)| row.session == want);
                if found.is_some() {
                    let hint = if want == 2 { LinkHint::LocalAwdl } else { LinkHint::PeerAwdl };
                    assert_eq!(rows.last().unwrap().1, Some(hint), "session {i}");
                }
                found.map(|second| (second as u64 + 1).saturating_sub(session.start / SECOND))
            })
            .collect()
    }

    fn summary(label: &str, found: &[Option<u64>]) -> (usize, u64) {
        let mut times: Vec<u64> = found.iter().flatten().copied().collect();
        times.sort_unstable();
        let (median, worst) = (times.get(times.len() / 2).copied().unwrap_or(0), times.last().copied().unwrap_or(0));
        println!(
            "awdl detection, {label}: {} of {} sessions, median {median} s, slowest {worst} s",
            times.len(),
            found.len()
        );
        (times.len(), worst)
    }

    #[test]
    fn the_other_computer_recognises_a_macs_sessions_from_timing_alone() {
        // The Mac is idle, so its keepalives flow: 14 samples a second.
        let (found, worst) = summary("timing, heartbeats and keepalives", &seconds_to_detect(true, None, 1));
        assert_eq!(found, 27);
        assert!(worst <= 8, "slowest {worst} s");
        // The same on the grid of 16 AWDL slots instead of the bench's 260 ms.
        let (found, worst) =
            summary("timing, 262.144 ms grid", &seconds_to_detect(true, Some(262_144), 1));
        assert_eq!(found, 27);
        assert!(worst <= 8, "slowest {worst} s");
    }

    #[test]
    fn heartbeats_alone_find_the_long_sessions_only() {
        // The Mac sends audio or motion, so no keepalives come from it: four samples a second.
        // The short AirPlay sessions end before enough of them are late.
        let found = seconds_to_detect(false, None, 1);
        summary("timing, heartbeats only", &found);
        let lengths = session_lengths();
        for (length, found) in lengths.iter().zip(&found) {
            if *length >= 45 {
                assert!(found.is_some_and(|s| s <= 40), "a session of {length} s: {found:?}");
            }
        }
        assert!(found.iter().flatten().count() >= 12);
    }

    #[test]
    fn a_mac_recognises_its_own_sessions_with_the_counter_within_seconds() {
        for keepalives in [true, false] {
            let found = seconds_to_detect(keepalives, None, 2);
            let (count, worst) = summary(if keepalives { "counter, idle" } else { "counter, heartbeats only" }, &found);
            if keepalives {
                assert_eq!(count, 27);
                assert!(worst <= 5, "slowest {worst} s");
            }
        }
    }

    #[test]
    fn a_mac_that_is_driven_recognises_its_session_from_held_motion() {
        // The other computer sends motion, so no keepalives arrive and heartbeats are few;
        // the replay sees the bunches. Calm, then a session from second 30.
        let mut sampler = Sampler::new(77, false);
        let mut link = measured(30 * SECOND..70 * SECOND);
        let mut tx = 5u32;
        let rows = run(60, &mut sampler, &mut link, false, |s| {
            tx += u32::from(s > 30) * 4;
            (Some(tx), s > 30)
        });
        let found = rows.iter().position(|(row, _)| row.session == 2).unwrap();
        assert!((30..35).contains(&found), "second {found}");
        assert_eq!(rows[59].1, Some(LinkHint::LocalAwdl));
    }

    /// Run a link that has no AWDL session for `hours` and count the seconds that claim one.
    fn false_seconds(
        label: &str,
        hours: u64,
        keepalives: bool,
        link: Link<'_>,
        local: impl FnMut(u64) -> (Option<u32>, bool),
    ) -> usize {
        let mut sampler = Sampler::new(0xC0FFEE, keepalives);
        let rows = run(hours * 3600, &mut sampler, link, true, local);
        let wrong = rows.iter().filter(|(row, hint)| row.session != 0 || hint.is_some()).count();
        let peak = rows.iter().map(|(row, _)| row.contrast_pct).max().unwrap_or(0);
        println!("awdl false positives, {label}: {wrong} of {} seconds, highest contrast {peak}", rows.len());
        wrong
    }

    /// The counter of a Mac without a session: it rises in 22 of 308 seconds.
    fn idle_counter(seed: u64) -> impl FnMut(u64) -> (Option<u32>, bool) {
        let (mut rng, mut tx) = (Rng(seed), 0u32);
        move |_| {
            tx += u32::from(rng.below(308) < 22) * 3;
            (Some(tx), false)
        }
    }

    #[test]
    fn a_calm_link_with_a_rising_counter_is_not_a_session() {
        let mut calm = |_: u64| (0u64, false);
        // Rising now and then, as measured outside sessions.
        assert_eq!(false_seconds("calm, counter as measured", 2, true, &mut calm, idle_counter(3)), 0);
        // Rising in every second.
        let mut tx = 0u32;
        let always = |_| {
            tx += 5;
            (Some(tx), false)
        };
        assert_eq!(false_seconds("calm, counter always rising", 2, true, &mut calm, always), 0);
    }

    #[test]
    fn plain_loss_is_not_a_session() {
        for (permille, label) in [(10, "1% loss"), (30, "3% loss"), (80, "8% loss")] {
            let mut rng = Rng(11);
            let mut lossy = move |_: u64| (0u64, rng.chance(permille));
            assert_eq!(false_seconds(label, 2, true, &mut lossy, idle_counter(5)), 0);
            let mut rng = Rng(12);
            let mut lossy = move |_: u64| (0u64, rng.chance(permille));
            assert_eq!(false_seconds(label, 2, false, &mut lossy, windows_side), 0);
        }
    }

    #[test]
    fn a_slow_link_is_not_a_session() {
        // Everything takes 150 ms more, steadily: the floor moves, nothing is held up.
        let mut slow = |_: u64| (150_000u64, false);
        assert_eq!(false_seconds("slow", 2, true, &mut slow, idle_counter(7)), 0);
        // A link whose delay wanders slowly between 0 and 120 ms over a minute.
        let mut wandering = |at_us: u64| {
            let phase = (at_us % 60_000_000) as f64 / 60_000_000.0 * std::f64::consts::TAU;
            ((60_000.0 + 60_000.0 * phase.sin()) as u64, false)
        };
        assert_eq!(false_seconds("slowly wandering", 2, true, &mut wandering, windows_side), 0);
    }

    #[test]
    fn jitter_without_the_rhythm_is_not_a_session() {
        // Every packet on its own: three in ten wait up to 100 ms.
        let mut rng = Rng(21);
        let mut jitter = move |_: u64| (if rng.chance(300) { rng.below(100_000) } else { 0 }, false);
        assert_eq!(false_seconds("jitter per packet", 4, true, &mut jitter, windows_side), 0);
        let mut rng = Rng(22);
        let mut jitter = move |_: u64| (if rng.chance(300) { rng.below(100_000) } else { 0 }, false);
        assert_eq!(false_seconds("jitter per packet, heartbeats only", 4, false, &mut jitter, windows_side), 0);
        let mut rng = Rng(23);
        let mut jitter = move |_: u64| (if rng.chance(300) { rng.below(100_000) } else { 0 }, false);
        assert_eq!(false_seconds("jitter per packet, a Mac's idle counter", 4, true, &mut jitter, idle_counter(8)), 0);

        // Absences as long and as frequent as AWDL's, but at random times: the same delays
        // without the grid. On a Mac the counter rises as it does outside sessions.
        let random_absences = |seed: u64| {
            let (mut rng, mut from, mut until) = (Rng(seed), 0u64, 0u64);
            move |at_us: u64| {
                while at_us >= until {
                    from = until + rng.below(365_000);
                    until = from + 60_000 + rng.below(40_000);
                }
                (if at_us >= from { until - at_us } else { 0 }, false)
            }
        };
        let mut link = random_absences(31);
        assert_eq!(false_seconds("random absences", 4, true, &mut link, windows_side), 0);
        let mut link = random_absences(32);
        assert_eq!(false_seconds("random absences, heartbeats only", 4, false, &mut link, windows_side), 0);
        let mut link = random_absences(33);
        assert_eq!(false_seconds("random absences, a Mac's idle counter", 4, true, &mut link, idle_counter(9)), 0);
    }

    #[test]
    fn absences_on_another_grid_are_not_a_session() {
        // A radio that leaves on a 204.8 ms or a 307.2 ms grid (two and three beacon
        // intervals) is unsteady, but it is not AWDL.
        for period in [204_800, 307_200, 100_000, 131_072] {
            let mut link = absences(0..u64::MAX, period);
            let label = format!("absences every {} ms", period / 1000);
            assert_eq!(false_seconds(&label, 1, true, &mut link, windows_side), 0);
        }
    }

    #[test]
    fn a_single_bad_second_is_not_a_session() {
        // Once a minute the radio is away three times within one second, as in a session.
        let mut link = |at_us: u64| absences(0..u64::MAX, 262_144)(if at_us % 60_000_000 < SECOND { at_us } else { u64::MAX });
        let mut tx = 0u32;
        // The counter rises in exactly those seconds.
        let counter = |s: u64| {
            tx += u32::from(s % 60 <= 1) * 2;
            (Some(tx), false)
        };
        assert_eq!(false_seconds("one bad second a minute", 2, true, &mut link, counter), 0);
    }

    #[test]
    fn a_stutter_that_merely_starts_near_a_counter_rise_can_be_taken_for_a_session() {
        // The limit of the counter rule, stated as a number: episodes of random absences,
        // 20 s long, once a minute, on a Mac whose counter rises as it does outside sessions.
        let (mut rng, mut from, mut until) = (Rng(41), 0u64, 0u64);
        let mut link = move |at_us: u64| {
            if at_us % 60_000_000 >= 20_000_000 {
                return (0, false);
            }
            while at_us >= until {
                from = until.max(at_us) + rng.below(365_000);
                until = from + 60_000 + rng.below(40_000);
            }
            (if at_us >= from { until - at_us } else { 0 }, false)
        };
        let mut sampler = Sampler::new(43, true);
        let rows = run(4 * 3600, &mut sampler, &mut link, false, idle_counter(13));
        let episodes = 4 * 60;
        let named = (0..episodes)
            .filter(|e| rows[e * 60..e * 60 + 25].iter().any(|(row, _)| row.session != 0))
            .count();
        println!("awdl false positives, episodes of random absences on a Mac: {named} of {episodes} episodes");
        assert!(named <= episodes / 10, "{named}");
    }

    #[test]
    fn the_hint_names_the_side_is_remembered_for_five_minutes_and_needs_a_mac() {
        // A Windows peer with the rhythm: unsteady, but no AWDL hint (nothing to advise).
        let mut sampler = Sampler::new(5, true);
        let mut link = measured(10 * SECOND..50 * SECOND);
        let rows = run(60, &mut sampler, &mut link, false, windows_side);
        assert!(rows.iter().all(|(row, hint)| row.session == 0 && hint.is_none()));
        assert!(rows.iter().any(|(row, _)| row.contrast_pct >= 100));

        // A Mac peer: the hint appears in the session and stays 300 s after its last second.
        let mut sampler = Sampler::new(5, true);
        let mut link = measured(10 * SECOND..50 * SECOND);
        let rows = run(400, &mut sampler, &mut link, true, windows_side);
        let last = rows.iter().rposition(|(row, _)| row.session == 1).unwrap();
        assert!((49..58).contains(&last), "{last}");
        assert!(rows[last..=last + 300].iter().all(|(_, hint)| *hint == Some(LinkHint::PeerAwdl)));
        assert_eq!(rows[last + 301].1, None);
        // The period it reports is the grid's.
        let periods: Vec<u32> = rows[30..50].iter().map(|(row, _)| row.period_us).collect();
        assert!(periods.iter().all(|p| (259_000..=261_000).contains(p)), "{periods:?}");
    }

    #[test]
    fn a_new_connection_and_a_peer_that_left_start_from_nothing() {
        let mut watch = AwdlWatch::default();
        let mut sampler = Sampler::new(9, true);
        let mut link = measured(0..u64::MAX);
        let mut second = |watch: &mut AwdlWatch, s: u64, host: HostId, conn: u64| {
            let (samples, lost) = sampler.second(s * SECOND, &mut link);
            let input = LinkInput { host, conn, peer_is_mac: true, samples: &samples, lost };
            watch.update(s * SECOND, None, false, &[input])
        };
        let mut report = AwdlReport::default();
        for s in 1..=20 {
            report = second(&mut watch, s, MAC, 1);
        }
        assert_eq!(report.links[&MAC].session, 1);
        // The link is replaced: the samples of the old one say nothing about the new one,
        // but the hint for this computer is still remembered.
        report = second(&mut watch, 21, MAC, 2);
        assert_eq!((report.links[&MAC].session, report.links[&MAC].contrast_pct), (0, 0));
        assert_eq!(report.hints.get(&MAC), Some(&LinkHint::PeerAwdl));
        // Another computer takes its place: nothing is carried over.
        let other = Uuid::from_u128(2);
        report = second(&mut watch, 22, other, 1);
        assert!(report.hints.is_empty());
        assert_eq!(watch.links.len(), 1);
    }

    #[test]
    fn dont_show_again_leaves_only_the_plain_hint() {
        let (awdl, plain) = (Some(LinkHint::PeerAwdl), Some(LinkHint::PeerUnstable));
        assert_eq!(shown_hint(true, awdl, plain), awdl);
        assert_eq!(shown_hint(true, None, plain), plain);
        assert_eq!(shown_hint(false, awdl, plain), plain);
        assert_eq!(shown_hint(false, awdl, None), None);
    }

    #[test]
    fn the_counter_delta_ignores_the_first_reading_and_wraps() {
        let mut watch = AwdlWatch::default();
        let tx = |watch: &mut AwdlWatch, s: u64, counter: Option<u32>| watch.update(s * SECOND, counter, false, &[]).tx_pkts;
        assert_eq!(tx(&mut watch, 1, Some(4_000_000_000)), 0);
        assert_eq!(tx(&mut watch, 2, Some(4_000_000_007)), 7);
        assert_eq!(tx(&mut watch, 3, Some(u32::MAX)), u64::from(u32::MAX - 4_000_000_007));
        assert_eq!(tx(&mut watch, 4, Some(2)), 3);
        assert_eq!(tx(&mut watch, 5, None), 0);
        assert_eq!(tx(&mut watch, 6, Some(50)), 0);
    }

    #[test]
    fn judging_a_disturbed_link_costs_well_under_a_millisecond_a_second() {
        // The worst case: a full window of 14 samples a second, a third of them held up.
        let mut sampler = Sampler::new(1, true);
        let mut link = measured(0..u64::MAX);
        let mut rhythm = LinkRhythm::default();
        let mut spent = Vec::new();
        for s in 1..=60u64 {
            let (samples, lost) = sampler.second(s * SECOND, &mut link);
            let started = Instant::now();
            let verdict = rhythm.feed(s * SECOND, 1, &samples, lost);
            spent.push(started.elapsed());
            assert!(verdict.rhythm || s < 10, "second {s}: {verdict:?}");
        }
        spent.sort_unstable();
        // And a calm link, which is what nearly every second is.
        let mut calm_link = |_: u64| (0u64, false);
        let mut calm = LinkRhythm::default();
        let mut calm_spent = Vec::new();
        for s in 1..=60u64 {
            let (samples, lost) = sampler.second((60 + s) * SECOND, &mut calm_link);
            let started = Instant::now();
            calm.feed((60 + s) * SECOND, 1, &samples, lost);
            calm_spent.push(started.elapsed());
        }
        calm_spent.sort_unstable();
        println!(
            "awdl detection cost per link and second: disturbed median {:?}, worst {:?}; calm median {:?}, worst {:?}",
            spent[30], spent[59], calm_spent[30], calm_spent[59]
        );
        if !cfg!(debug_assertions) {
            assert!(spent[30] < Duration::from_millis(1));
        }
    }
}
