//! Simulated display, never real input. See tools/link-bench/derive_schedule.py.
//! Echo is round trip, direction unknown. F puts the whole observed reply
//! gap on the forward link, H half, starting at the same instant (uncertain
//! by 20 ms, 8 in e3). FIFO, no loss. Half-RTTs outside holes in recorded
//! order, sampled at the probe cadence, rotated by variant. The compact cases
//! cycle 128 samples. Unlike awdl_ready's fixed 260 ms spacing and instant
//! drain, starts often alternate ~200/320 ms and release spans vary. No
//! 200-420 ms long absences were seen. Silence is not proof of radio loss.
//!
//! Like weak_link_bench we model the sender (udp.rs reads the real clock),
//! run the real MotionReplay and assume an immediately serviced inject queue.
//! No clicks, focus changes, OS injection cost or scanout. Even 2 s at
//! 500 packets/s fits INJECT_QUEUE_DROPPABLE_CAP. Reliable-stream blocking
//! needs a separate transport harness. No TCP claim follows from this test.

use super::motion_replay::Tuning;
use super::weak_link_bench::{play, Lane, Packet};
use seam_proto::Motion;

const SECOND: u64 = 1_000_000;
const VARIANTS: u64 = 16;
const DATA: &str = include_str!("recorded_link_schedule.tsv");

#[derive(Clone, Copy)]
struct Hole {
    start: u64,
    length: u64,
    span: u64,
}

struct Schedule {
    case: u64,
    end: u64,
    step: u64,
    delays: Vec<u64>,
    holes: Vec<Hole>,
}

fn parse(data: &str) -> Vec<Schedule> {
    let mut lines = data.lines().map(|l| {
        l.split_whitespace()
            .map(|v| v.parse::<u64>().unwrap())
            .collect::<Vec<_>>()
    });
    let mut out = vec![];
    while let Some(header) = lines.next() {
        let [case, end, step, count]: [u64; 4] = header.try_into().unwrap();
        let delays = lines.next().unwrap();
        let holes = (0..count)
            .map(|_| {
                let [start, length, span]: [u64; 3] = lines.next().unwrap().try_into().unwrap();
                Hole {
                    start,
                    length,
                    span,
                }
            })
            .collect();
        out.push(Schedule {
            case,
            end,
            step,
            delays,
            holes,
        });
    }
    out
}

#[derive(Clone, Copy)]
struct Hand {
    interval: u64,
    phase: u64,
    rest_phase: Option<u64>,
    pause: Option<(u64, u64)>,
    frame: u64,
    variant: u64,
}

impl Hand {
    fn new(rate: u64, rests: bool, v: u64) -> Self {
        let interval = SECOND / rate;
        Self {
            interval,
            phase: v * interval / VARIANTS,
            pause: None,
            rest_phase: rests.then_some((v * 5 % VARIANTS) * 7 * SECOND / VARIANTS),
            frame: (v * 7 % VARIANTS) * SECOND / (60 * VARIANTS),
            variant: v,
        }
    }

    // Start of the current stroke, or None while resting.
    fn moving(self, t: u64) -> Option<u64> {
        if let Some((start, end)) = self.pause {
            return if t < start {
                Some(0)
            } else if t < end {
                None
            } else {
                Some(end)
            };
        }
        let Some(offset) = self.rest_phase else {
            return Some(0);
        };
        let p = (t + offset) % (7 * SECOND);
        match p {
            0..3_000_000 => Some(t.saturating_sub(p)),
            4_000_000..5_000_000 => Some(t.saturating_sub(p - 4 * SECOND)),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Rule {
    Old(Tuning),
    Ideal,
}

#[derive(Clone, Copy, Default)]
struct Position {
    seq: u64,
    at: u64,
    capture: u64,
    travel: u64,
}

struct Display {
    shown: Vec<Position>,
}

// Virtual equivalent of udp.rs enqueue_motion, adaptive_motion_pace
// and the single pending slot. Captures win ties with a pacing deadline.
fn send(end: u64, h: Hand, mut deliver: impl FnMut(u64, Option<Position>)) -> u64 {
    let mut last_tx = 0u64;
    let mut oldest = None;
    let mut seq = 0;
    let mut travel = 0;
    let mut ewma = 8000;
    let mut previous = None;
    for capture in (h.phase..end).step_by(h.interval as usize) {
        if h.moving(capture).is_none() {
            continue;
        }
        if let Some(prev) = previous {
            let dt = capture - prev;
            if dt < 50_000 {
                ewma = (3 * ewma + dt) / 4;
            }
        }
        previous = Some(capture);
        seq += 1; // Count reports before coalescing, never during a rest.
                  // 1000 units/s, represented in thousandths for exact travel.
        travel += h.interval;
        let first = *oldest.get_or_insert(capture);
        let pace = if ewma <= 2500 { 3000 } else { 2000 };
        let due = if travel == h.interval {
            capture
        } else {
            (last_tx + pace).min(first + 2000).max(capture)
        };
        let next = capture + h.interval;
        if due >= next && next < end && h.moving(next).is_some() {
            continue;
        }
        while last_tx + 100_000 <= due {
            last_tx += 100_000;
            deliver(last_tx, None);
        }
        deliver(
            due,
            Some(Position {
                seq,
                capture,
                travel,
                at: 0,
            }),
        );
        oldest = None;
        last_tx = due;
    }
    travel
}

fn arrivals(s: &Schedule, variant: u64) -> impl FnMut(u64) -> u64 + '_ {
    let mut idx = 0;
    let mut last_arrival = 0;
    let rotation = variant as usize * s.delays.len() / VARIANTS as usize;
    move |sent: u64| {
        while idx < s.holes.len() && s.holes[idx].start + s.holes[idx].length <= sent {
            idx += 1
        }
        let mut at = sent + s.delays[(rotation + (sent / s.step) as usize) % s.delays.len()];
        if let Some(g) = s.holes.get(idx).filter(|g| sent >= g.start) {
            at = g.start + g.length + (sent - g.start) * g.span / g.length;
        }
        last_arrival = at.max(last_arrival);
        last_arrival
    }
}

fn packets(s: &Schedule, h: Hand) -> (Vec<Packet>, u64) {
    let mut packets = Vec::new();
    let mut arrival = arrivals(s, h.variant);
    let deliver = |sent: u64, packet: Option<Position>| {
        let p = packet.unwrap_or_default();
        packets.push(Packet {
            press: 0,
            lane: if packet.is_some() {
                Lane::Motion
            } else {
                Lane::Keepalive
            },
            motion: Motion {
                epoch: 1,
                seq: p.seq,
                cum_dx: p.travel as f64,
                cum_dy: 0.0,
            },
            hand_us: packet.map_or(sent, |p| p.capture),
            arrival_us: arrival(sent),
        });
    };
    let travel = send(s.end, h, deliver);
    (packets, travel)
}

// Only sent reports can be displayed. Coalesced reports leave unused
// entries in this table. Index zero is the synthetic initial position.
fn capture_times(packets: &[Packet]) -> Vec<u64> {
    let mut times = vec![0];
    for p in packets.iter().filter(|p| matches!(p.lane, Lane::Motion)) {
        let i = p.motion.seq as usize;
        assert!(i >= times.len());
        times.resize(i, 0);
        times.push(p.hand_us);
    }
    times
}

fn drive(packets: &[Packet], travel: u64, rule: Rule) -> Display {
    let mut shown = Vec::with_capacity(packets.len() + 1);
    shown.push(Position::default());
    let times = capture_times(packets);
    let mut show = |at, m: Motion| {
        if m.seq > shown.last().unwrap().seq {
            shown.push(Position {
                at,
                seq: m.seq,
                capture: times[m.seq as usize],
                travel: m.cum_dx as u64,
            });
        }
    };
    match rule {
        Rule::Old(t) => {
            // A new arrival can bring an earlier release forward. At
            // 05b7a2e play again uses the earlier due time instead of
            // clamping it to that arrival. R0 differs in 21 rows even
            // with skip_after disabled. Keep the shared timeline visible.
            for p in play(packets, t).shown {
                show(p.shown_us, p.motion)
            }
        }
        Rule::Ideal => {
            for p in packets {
                if matches!(p.lane, Lane::Motion) {
                    show(p.arrival_us, p.motion)
                }
            }
        }
    }
    let display = Display { shown };
    check_travel(&display, travel);
    display
}

fn check_travel(display: &Display, travel: u64) {
    assert_eq!(
        display.shown.last().unwrap().travel,
        travel,
        "lost cumulative travel"
    );
}

// All values integral. Age is measured from the actual report (before pacing).
// After a rest a new stroke starts at age zero until its first update.
// Recover to <= the last pre-hole age on the moving 1 ms grid. A new
// hole, rest or end censors an unfinished recovery. Report these separately.
const LABELS: &str = concat!(
    "p50_us p95_us p99_us p999_us max_us ms50_per600s ms500_per600s ",
    "recovery50_us recovery95_us recovery_max_us censored extra30_permyriad ",
    "frozen_frames max_step_milliunits extra50_permyriad last_extra30_after_burst_us"
);
type Metrics = [i64; 16];

// Statistics for the entire run, within bursts, and in the following 5 s.
// The post-burst tail is the last moving tick >30 ms behind ideal in
// those 5 s (maximum across bursts). It can include a rest or a relapse.
#[derive(Default)]
struct Stats {
    counts: Vec<u32>,
    other: Vec<u64>,
    n: u64,
    values: Metrics,
}

impl Stats {
    fn sample(&mut self, age: u64, extra: u64, phase: u64, tail: u64) {
        // All captures are on the same grid modulo 1 ms. Only the
        // start of a stroke before its first arrival needs a separate bin.
        let shifted = age + phase;
        if shifted.is_multiple_of(1000) {
            let i = (shifted / 1000) as usize;
            if i >= self.counts.len() {
                self.counts.resize((i + 1).next_power_of_two(), 0)
            }
            self.counts[i] += 1;
        } else {
            self.other.push(age)
        }
        self.n += 1;
        let m = &mut self.values;
        m[4] = m[4].max(age as i64);
        m[5] += i64::from(age > 50_000);
        m[6] += i64::from(age > 500_000);
        if extra > 30_000 {
            m[11] += 1;
            m[15] = m[15].max(tail as i64);
        }
        m[14] += i64::from(extra > 50_000);
    }

    fn finish(mut self, phase: u64) -> Metrics {
        if self.n == 0 {
            return self.values;
        }
        let mut bins: Vec<_> = self
            .counts
            .into_iter()
            .enumerate()
            .filter(|&(_, n)| n > 0)
            .map(|(i, n)| (i as u64 * 1000 - phase, n))
            .collect();
        bins.extend(self.other.into_iter().map(|age| (age, 1)));
        bins.sort_unstable();
        let mut cumulative = 0;
        let mut rank = 0;
        for (age, n) in bins {
            cumulative += u64::from(n);
            while rank < 4 && cumulative * 1000 >= self.n * [500, 950, 990, 999][rank] {
                self.values[rank] = age as i64;
                rank += 1;
            }
        }
        for i in [5, 6, 11, 14] {
            self.values[i] =
                self.values[i] * (if i <= 6 { 600_000 } else { 10_000 }) / self.n as i64;
        }
        self.values
    }
}

fn bursts(s: &Schedule) -> Vec<(u64, u64)> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < s.holes.len() {
        let first = i;
        let mut end = s.holes[i].start + s.holes[i].length;
        i += 1;
        while i < s.holes.len() && s.holes[i].start <= end + 2 * SECOND {
            end = s.holes[i].start + s.holes[i].length;
            i += 1;
        }
        if i - first >= 10 {
            groups.push((s.holes[first].start, end))
        }
    }
    groups
}

fn region(groups: &[(u64, u64)], next: &mut usize, t: u64) -> (usize, u64) {
    while *next < groups.len() && groups[*next].1 + 5 * SECOND <= t {
        *next += 1
    }
    match groups.get(*next) {
        Some(&(start, end)) if t >= start && t < end => (1, 0),
        Some(&(_, end)) if t >= end => (2, t - end),
        _ => (0, 0),
    }
}

fn measure(s: &Schedule, h: Hand, d: &Display, ideal: &Display) -> [Metrics; 3] {
    let groups = bursts(s);
    let mut group = 0;
    let mut stats: [Stats; 3] = Default::default();
    let phase = h.phase % 1000;
    let (mut pos, mut reference, mut hole) = (0, 0, 0);
    let mut prev = None;
    let mut waiting = None;
    let mut recovered = vec![];
    let mut censored = 0;
    for t in (0..s.end).step_by(1000) {
        while pos + 1 < d.shown.len() && d.shown[pos + 1].at <= t {
            pos += 1
        }
        while reference + 1 < ideal.shown.len() && ideal.shown[reference + 1].at <= t {
            reference += 1
        }
        if hole < s.holes.len() && s.holes[hole].start <= t {
            censored += i64::from(waiting.is_some());
            let g = s.holes[hole];
            waiting = prev.map(|age| (g.start + g.length, age));
            hole += 1;
        }
        let Some(onset) = h.moving(t) else {
            prev = None;
            censored += i64::from(waiting.take().is_some());
            continue;
        };
        let age = t - d.shown[pos].capture.max(onset);
        prev = Some(age);
        if let Some((end, base)) = waiting {
            if t >= end && age <= base {
                recovered.push((t - end) as i64);
                waiting = None;
            }
        }
        let best = t - ideal.shown[reference].capture.max(onset);
        let extra = age.checked_sub(best).expect("ahead of newest arrival");
        let (part, tail) = region(&groups, &mut group, t);
        stats[0].sample(age, extra, phase, tail);
        if part != 0 {
            stats[part].sample(age, extra, phase, tail)
        }
    }
    censored += i64::from(waiting.is_some());
    let mut results = stats.map(|a| a.finish(phase));
    let result = &mut results[0];
    recovered.sort_unstable();
    if !recovered.is_empty() {
        for (j, q) in [50, 95, 100].into_iter().enumerate() {
            result[7 + j] = recovered[(recovered.len() * q).div_ceil(100) - 1];
        }
    }
    result[10] = censored;
    group = 0;
    pos = 0;
    let mut last = 0;
    let mut frame = 0;
    // Include the drain in step size, but count freezes only for full
    // frames of movement. Frames use exact rational 60 Hz spacing.
    while pos + 1 < d.shown.len() || h.frame + frame * SECOND / 60 < s.end {
        let t = h.frame + frame * SECOND / 60;
        while pos + 1 < d.shown.len() && d.shown[pos + 1].at <= t {
            pos += 1
        }
        let step = d.shown[pos].travel - last;
        let frozen = frame > 0
            && t < s.end
            && step == 0
            && h.moving(t)
                .is_some_and(|onset| onset <= h.frame + (frame - 1) * SECOND / 60);
        let (part, _) = region(&groups, &mut group, t);
        for (i, m) in results.iter_mut().enumerate() {
            if i == 0 || i == part {
                m[13] = m[13].max(step as i64);
                m[12] += i64::from(frozen);
            }
        }
        last = d.shown[pos].travel;
        frame += 1;
    }
    results
}

fn variants(s: &Schedule, rate: u64, rests: bool, rule: Rule) -> [[Vec<Metrics>; 3]; 2] {
    let mut rows: [[Vec<Metrics>; 3]; 2] = Default::default();
    for v in 0..VARIANTS {
        let h = Hand::new(rate, rests, v);
        let (packets, travel) = packets(s, h);
        let ideal = drive(&packets, travel, Rule::Ideal);
        let candidate = drive(&packets, travel, rule);
        for (out, d) in rows.iter_mut().zip([&candidate, &ideal]) {
            for (part, m) in out.iter_mut().zip(measure(s, h, d, &ideal)) {
                part.push(m)
            }
        }
    }
    rows
}

// Each column is lower-is-better. A smaller recovery among fewer
// completed recoveries must also be checked against the censored count.
fn summarize(rows: &[Metrics]) -> [(i64, i64, i64, usize); 16] {
    std::array::from_fn(|i| {
        let mut values: Vec<_> = rows.iter().map(|a| a[i]).collect();
        values.sort_unstable();
        let mid = values.len() / 2;
        (
            (values[mid - 1] + values[mid]) / 2,
            values[0],
            *values.last().unwrap(),
            values.iter().filter(|&&n| n > 0).count(),
        )
    })
}

fn paired(old: &[Metrics], new: &[Metrics]) -> [(i64, i64, i64, usize); 16] {
    assert_eq!(old.len(), new.len());
    let diff: Vec<Metrics> = old
        .iter()
        .zip(new)
        .map(|(a, b)| std::array::from_fn(|i| b[i] - a[i]))
        .collect();
    summarize(&diff)
}

fn table(s: &Schedule, kind: &str) {
    for rate in [125, 250, 500, 1000] {
        for rests in [false, true] {
            let [old, ideal] = variants(s, rate, rests, Rule::Old(Tuning::default()));
            for (i, part) in ["all", "burst", "after"].iter().enumerate() {
                if i > 0 && bursts(s).is_empty() {
                    break;
                }
                assert_eq!(paired(&old[i], &old[i]), [(0, 0, 0, 0); 16]);
                for (label, rows) in [("old", &old[i]), ("ideal", &ideal[i])] {
                    print!(
                        "ROW {} {kind}-{part} {rate} {} {label}",
                        s.case,
                        if rests { "rests" } else { "steady" }
                    );
                    for (j, (mid, min, max, _)) in summarize(rows).into_iter().enumerate() {
                        // Recovery belongs to the whole trace, across section boundaries.
                        if i != 0 && (7..=10).contains(&j) {
                            print!(" -")
                        } else {
                            print!(" {mid}[{min},{max}]")
                        }
                    }
                    println!();
                }
            }
        }
    }
}

fn recorded(data: &str) {
    println!("Simulated UDP on echo schedules. Median[min,max] of 16 phases. {LABELS}");
    for mut s in parse(data) {
        table(&s, "F");
        for g in &mut s.holes {
            g.length /= 2
        }
        table(&s, "H");
    }
}

#[test]
fn distilled() {
    recorded(DATA);
}

fn full_data() -> Option<String> {
    let Some(dir) = std::env::var_os("SEAM_LINK_TRACES")
        .map(std::path::PathBuf::from)
        .filter(|p| (1..=4).all(|n| p.join(format!("e{n}.tsv")).is_file()))
    else {
        println!("skipped: set SEAM_LINK_TRACES to a folder containing e1.tsv through e4.tsv");
        return None;
    };
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tools/link-bench/derive_schedule.py");
    let out = std::process::Command::new(if cfg!(windows) { "python" } else { "python3" })
        .arg("-I")
        .arg(script)
        .arg(dir)
        .arg("--full")
        .output()
        .expect("Python 3");
    assert!(out.status.success(), "schedule derivation failed");
    Some(String::from_utf8(out.stdout).unwrap())
}

#[test]
fn full_traces() {
    if let Some(data) = full_data() {
        recorded(&data)
    }
}

fn constant(length: u64) -> Schedule {
    Schedule {
        case: length / 1000,
        end: 2 * SECOND + length,
        step: 20_000,
        delays: vec![2000],
        holes: if length == 0 {
            vec![]
        } else {
            vec![Hole {
                start: SECOND,
                length,
                span: 0,
            }]
        },
    }
}

#[test]
fn long_silences() {
    println!("UDP constructed from the third computer's log shape, not a recorded trace. {LABELS}");
    for length in [SECOND, 1_500_000, 2 * SECOND] {
        table(&constant(length), "constructed")
    }
}

#[test]
fn base_delay_and_one_hole_by_hand() {
    let hand = Hand::new(250, false, 0);
    let old = Rule::Old(Tuning::default());
    let s = constant(0);
    let (pkts, travel) = packets(&s, hand);
    let d = drive(&pkts, travel, old);
    // Each 4 ms report arrives after 2 ms. Ages on grid: 2,3,4,5 ms.
    assert_eq!(d.shown[1].at, 2000);
    assert_eq!(
        &measure(&s, hand, &d, &d)[0][..5],
        &[3000, 5000, 5000, 5000, 5000]
    );
    let s = constant(100_000);
    let (pkts, travel) = packets(&s, hand);
    let ideal = drive(&pkts, travel, Rule::Ideal);
    // Report 996 arrives at 998. At 1099 its age is 103 ms. At
    // 1100 the newest is 1096 (age 4), at 1102 it is 1100 (age 2).
    // The pre-hole age was 3 ms, so recovery takes 2 ms.
    let m = measure(&s, hand, &ideal, &ideal)[0];
    assert_eq!((m[4], m[7], m[10]), (103_000, 2000, 0));
    let [[a, _, _], _] = variants(&s, 250, false, old);
    let [[b, _, _], _] = variants(&s, 250, false, old);
    assert_eq!(paired(&a, &b), [(0, 0, 0, 0); 16]);
    let mut worse = b;
    worse[0][4] += 1;
    assert_eq!(paired(&a, &worse)[4], (0, 0, 1, 1));
}

#[test]
#[should_panic(expected = "lost cumulative travel")]
fn losing_the_last_update_fails_the_bench() {
    let s = constant(100_000);
    let (pkts, travel) = packets(&s, Hand::new(250, false, 0));
    let mut d = drive(&pkts, travel, Rule::Old(Tuning::default()));
    d.shown.pop();
    check_travel(&d, s.end);
}

// run_link owns its hand, sender and frame metrics. Exercise a mixed
// keyboard/pointer workload separately from the constant speed age table.
#[test]
fn mixed_input_on_recorded_link() {
    use super::weak_link_bench::{run_link, Device, Setup};
    for s in parse(DATA) {
        let session_us = bursts(&s).first().copied();
        let mut arrival = arrivals(&s, 0);
        let out = run_link(
            |_, _, sent| Some(arrival(sent)),
            s.end,
            Device::Mouse1000,
            0,
            Setup {
                session_us,
                ..Setup::from(Tuning::default())
            },
        );
        assert!(out.presses_complete && out.presses_in_order);
        assert!(!out.press_delay_us.is_empty());
        assert_eq!(out.end_error, 0.0);
        if session_us.is_some() {
            assert!(!out.delay_after_us.is_empty());
            assert!(out.frozen_by_part[0] + out.frozen_by_part[1] > 0);
        }
    }
}

mod receiver;
mod stream;
#[test]
fn report_sequence() {
    let mut h = Hand::new(1000, false, 0);
    h.pause = Some((SECOND, SECOND + 250_000));
    let (p, _) = packets(&constant(0), h);
    let moves: Vec<_> = p
        .iter()
        .filter(|p| matches!(p.lane, Lane::Motion))
        .collect();
    let i = moves.partition_point(|p| p.hand_us < SECOND);
    assert_eq!(moves[i].motion.seq, moves[i - 1].motion.seq + 1);
    assert_eq!(moves[0].motion.seq, 1);
    assert!(moves
        .windows(2)
        .any(|w| w[1].motion.seq - w[0].motion.seq == 3));
    for p in moves {
        let rest = if p.hand_us >= SECOND { 250_000 } else { 0 };
        assert_eq!(p.motion.seq, (p.hand_us - rest) / 1000 + 1);
    }
}
