//! Codec screen at a fixed decode deadline. The DAC latency matrix lives in the parent module.
use super::{noise, Link, TraceFrame, CLICK_EVERY, FRAME_US};
use crate::codec::{AudioDecoder, AudioEncoder};
use crate::{DEFAULT_BITRATE_BPS, FRAME_FLOATS, FRAME_SAMPLES, MAX_OPUS_PACKET_BYTES};
use std::cell::RefCell;
use std::f64::consts::TAU;
use std::time::Instant;

const FRAMES: usize = 6_000;

// Capture the production receiver's first decode decision for each sequence.
// The normal DAC matrix and production builds allocate no deadline history.
thread_local! {
    static DEADLINES: RefCell<Option<(Instant, Vec<f64>)>> = const { RefCell::new(None) };
}

pub(super) fn start_deadlines(epoch: Instant) {
    DEADLINES.set(Some((epoch, vec![f64::INFINITY; FRAMES])));
}

pub(crate) fn record_deadline(seq: u32, now: Instant) {
    if (seq as usize) < FRAMES {
        DEADLINES.with_borrow_mut(|trace| {
            if let Some((epoch, times)) = trace {
                times[seq as usize] = times[seq as usize].min((now - *epoch).as_secs_f64() * 1e6);
            }
        });
    }
}

#[derive(Clone, Copy, Debug)]
enum Signal {
    Pilot,
    Speech,
    Music,
}

impl Signal {
    fn frame(self, seq: usize) -> [f32; FRAME_FLOATS] {
        let mut pcm = [0.0; FRAME_FLOATS];
        for (i, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let index = seq * FRAME_SAMPLES + i;
            let t = index as f64 / 48_000.0;
            let tone = |hz: f64| (TAU * hz * t).sin();
            match self {
                Self::Pilot => pair.fill(if seq.is_multiple_of(CLICK_EVERY) && i < 8 {
                    0.85
                } else {
                    (0.002 * tone(400.0)) as f32
                }),
                Self::Speech => {
                    // A changing fundamental, two broad vowel formants, syllables and frication.
                    let phase = TAU * 125.0 * t + 20.0 * tone(0.7);
                    let vowel = 0.5 + 0.5 * tone(1.1);
                    let voiced: f64 = (1..=18)
                        .map(|n| {
                            let hz = f64::from(n * 125);
                            let weight = (-((hz - 500.0 - 220.0 * vowel) / 175.0).powi(2)).exp()
                                + 0.6 * (-((hz - 1600.0 + 300.0 * vowel) / 220.0).powi(2)).exp();
                            weight * (phase * f64::from(n)).sin()
                        })
                        .sum();
                    let envelope = (TAU * 3.2 * t).sin().abs();
                    let hiss = f64::from(noise(index)) / f64::from(u32::MAX) - 0.5;
                    pair.fill(
                        (0.12 * voiced * envelope + 0.09 * hiss * (1.0 - envelope).powi(8)) as f32,
                    );
                }
                Self::Music => {
                    // Stereo chord changes, bass and a decaying percussive attack.
                    let beat = t * 2.5;
                    let root = [130.81, 174.61, 146.83, 196.0][beat as usize % 4];
                    let attack = (-36.0 * beat.fract()).exp();
                    let drum = attack * (0.23 * tone(72.0) + 0.08 * tone(3071.0));
                    for (ch, sample) in pair.iter_mut().enumerate() {
                        *sample = (drum
                            + 0.13 * tone(root)
                            + 0.13 * tone(root * (1.25 + ch as f64 * 0.25))
                            + 0.08 * tone(root * 2.0)) as f32;
                    }
                }
            }
        }
        pcm
    }
}

#[derive(Default)]
struct Energy {
    signal: f64,
    error: f64,
}

impl Energy {
    fn add(&mut self, input: &[f32], output: &[f32]) {
        for (&a, &b) in input.iter().zip(output) {
            self.signal += f64::from(a).powi(2);
            self.error += f64::from(a - b).powi(2);
        }
    }

    fn snr(&self) -> f64 {
        10.0 * (self.signal / self.error).log10()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Policy {
    Primary,
    RepeatPitch,
    Copy(usize, u32),
    Airtime(u32),
    Matched(bool),
}

/// A 256 kbit/s FIFO shared with a 1,100-byte packet every 60 ms in alternate busy seconds.
#[derive(Default)]
pub(super) struct Radio {
    free_us: f64,
    hold_until: usize,
}

impl Radio {
    pub(super) fn bitrate(&mut self, seq: usize, seed: usize, reduced: u32) -> u32 {
        let sent = (seq + 1) as f64 * FRAME_US;
        if (seq + seed) % 200 < 100 && (seq + seed).is_multiple_of(6) {
            self.free_us = self.free_us.max(sent) + 1100.0 * 8.0 / 0.256;
        }
        if self.free_us - sent > FRAME_US {
            self.hold_until = seq + 50;
        }
        if seq < self.hold_until {
            reduced
        } else {
            DEFAULT_BITRATE_BPS
        }
    }

    pub(super) fn send(&mut self, seq: usize, payload: usize) -> f64 {
        let sent = (seq + 1) as f64 * FRAME_US;
        // Include an assumed 64 bytes of transport and audio framing.
        self.free_us = self.free_us.max(sent) + (payload + 64) as f64 * 8.0 / 0.256;
        self.free_us - sent
    }
}

pub(super) struct BurstFeedback {
    report_at: f64,
    protect_until: f64,
}

impl Default for BurstFeedback {
    fn default() -> Self {
        Self {
            report_at: f64::INFINITY,
            protect_until: 0.0,
        }
    }
}

impl BurstFeedback {
    pub(super) fn report(&mut self, successor_arrival: f64) {
        // Leave 15 ms for reordering and 20 ms for the report to reach the sender.
        self.report_at = successor_arrival + 35_000.0;
    }

    pub(super) fn active(&mut self, sent: f64) -> bool {
        if sent >= self.report_at {
            self.protect_until = sent + 1_000_000.0;
            self.report_at = f64::INFINITY;
        }
        sent < self.protect_until
    }
}

struct Frame {
    primary: Vec<u8>,
    backup: Vec<u8>,
    arrival: f64,
    lost: bool,
    carries_copy: bool,
}

// Extend the last periodic stereo segment across the second and subsequent holes.
// Leave noise and attacks to Opus PLC when a period cannot be matched.
fn repeat_pitch(last: &[f32; FRAME_FLOATS], gap: usize, out: &mut [f32; FRAME_FLOATS]) {
    let tail = &last[FRAME_FLOATS - 128..];
    let energy: f32 = tail.iter().map(|s| s * s).sum();
    let (lag, error) = (48..=360)
        .step_by(2)
        .map(|lag| {
            let start = FRAME_FLOATS - 128 - lag * 2;
            let error: f32 = tail
                .iter()
                .zip(&last[start..])
                .map(|(a, b)| (a - b).powi(2))
                .sum();
            (lag, error)
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .unwrap();
    if error < 0.15 * energy {
        for (i, sample) in out.iter_mut().enumerate() {
            let offset = ((gap - 1) * FRAME_FLOATS + i) % (lag * 2);
            *sample = 0.5 * (*sample + last[FRAME_FLOATS - lag * 2 + offset]);
        }
    }
}

fn transmit(
    seed: usize,
    policy: Policy,
    input: &[[f32; FRAME_FLOATS]],
    payload_budget: usize,
) -> (Vec<Frame>, usize, usize) {
    let primary_rate = match policy {
        Policy::Copy(_, rate) => rate,
        _ => DEFAULT_BITRATE_BPS,
    };
    let mut enc = AudioEncoder::new(primary_rate).unwrap();
    let mut low = AudioEncoder::new(32_000).unwrap();
    let mut packets: Vec<Frame> = Vec::with_capacity(FRAMES);
    let mut wire = [0; MAX_OPUS_PACKET_BYTES];
    let mut bytes = 0;
    let mut radio = Radio::default();
    let mut feedback = BurstFeedback::default();
    let offset = seed * 240;
    for (seq, pcm) in input.iter().enumerate() {
        let sent = (seq + 1) as f64 * FRAME_US;
        let mut delay = 0.0;
        if let Policy::Airtime(rate) = policy {
            enc.set_bench_bitrate(radio.bitrate(seq, seed, rate));
        }
        let n = enc.encode_frame(pcm, &mut wire).unwrap();
        let primary = wire[..n].to_vec();
        let backup = if matches!(policy, Policy::Copy(..)) {
            let n = low.encode_frame(pcm, &mut wire).unwrap();
            wire[..n].to_vec()
        } else {
            Vec::new()
        };
        let lost = Link::W3.lost(seq + offset);
        let mut carries_copy = false;
        bytes += n;
        if let Policy::Copy(lag, _) = policy {
            if seq >= lag && feedback.active(sent) {
                let extra = packets[seq - lag].backup.len() + 2;
                // The reduced primary may spend only bytes saved against the measured
                // 112 kbit/s primary on this signal, paced over the duration of the run.
                let within_budget = primary_rate == DEFAULT_BITRATE_BPS
                    || (bytes + extra) as u64
                        <= payload_budget as u64 * (seq + 1) as u64 / FRAMES as u64;
                if n + extra <= MAX_OPUS_PACKET_BYTES && within_budget {
                    carries_copy = true;
                    bytes += extra;
                }
            }
        }
        if matches!(policy, Policy::Airtime(_)) {
            delay = radio.send(seq, n);
        }
        let arrival = Link::W3.arrival(seq + offset, sent + delay);
        if !lost && seq >= 2 && packets[seq - 1].lost && packets[seq - 2].lost {
            // A report after the first surviving successor, a reorder guard and the return path.
            feedback.report(arrival);
        }
        packets.push(Frame {
            primary,
            backup,
            arrival,
            lost,
            carries_copy,
        });
    }

    let lookahead = (enc.lookahead_ms() * 48.0).round() as usize * 2;
    (packets, bytes, lookahead)
}

// Accrue the reference's byte allowance as it is encoded, including framing and padding.
// Each run starts with an empty feedback history. The decision only uses reports
// that have completed the reorder guard and the return trip.
fn transmit_matched(
    seed: usize,
    copy: bool,
    input: &[[f32; FRAME_FLOATS]],
    trace: &[TraceFrame],
) -> (Vec<Frame>, usize, usize) {
    let mut reference = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
    let mut primary = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
    let mut side = AudioEncoder::new(32_000).unwrap();
    let mut wire = [0; MAX_OPUS_PACKET_BYTES];
    let mut packets: Vec<Frame> = Vec::with_capacity(input.len());
    let mut protect_until = 0.0;
    let mut reports = std::collections::VecDeque::new();
    let mut transit = 0.0;
    let mut bytes = 0;
    let mut padding = 0;
    let mut credit = 0;
    let mut copies = 0;
    let mut adapted = false;
    // Charge the candidate for a separate authenticated reverse datagram per report.
    const REPORT_BYTES: usize = 80;
    let mut report_debt = 0;
    let mut report_bytes = 0;
    for (seq, pcm) in input.iter().enumerate() {
        let sent = (seq + 1) as f64 * FRAME_US + trace[seq].encode_us;
        while reports.front().is_some_and(|&(at, _)| at <= sent) {
            let (at, delay) = reports.pop_front().unwrap();
            protect_until = at + 1_000_000.0;
            report_debt += REPORT_BYTES;
            adapted = true;
            transit = delay;
        }
        let budget = reference.encode_frame(pcm, &mut wire).unwrap();
        credit += budget;
        let payment = report_debt.min(credit.saturating_sub(budget / 2));
        report_debt -= payment;
        credit -= payment;
        let mut main = wire[..budget].to_vec();
        let active = copy
            && sent < protect_until
            && 2.0 * FRAME_US + trace[seq].encode_us + transit <= 42_500.0;
        if copy {
            primary.set_bench_bitrate(if active { 80_000 } else { DEFAULT_BITRATE_BPS });
            let limit = if !adapted {
                // Before any adaptation the two primary encoders have identical state.
                wire.len()
            } else {
                credit.min(wire.len())
            };
            let n = primary.encode_frame(pcm, &mut wire[..limit]).unwrap();
            main = wire[..n].to_vec();
        }
        let extra = if active && seq >= 2 {
            packets[seq - 2].backup.len() + 2
        } else {
            0
        };
        let carries_copy = extra > 0 && main.len() + extra <= credit.min(wire.len());
        let n = side.encode_frame(pcm, &mut wire).unwrap();
        let backup = wire[..n].to_vec();
        let link = Link::Burst(seed);
        let lost = link.lost(seq);
        let arrival = link.arrival(seq, sent + trace[seq].net_us);
        let delay = arrival - sent;
        if copy && seq >= 2 && !lost && packets[seq - 1].lost && packets[seq - 2].lost {
            reports.push_back((arrival + 35_000.0, delay));
            report_bytes += REPORT_BYTES;
        }
        let used = main.len() + if carries_copy { extra } else { 0 };
        credit -= used;
        // Bank at most one small packet of savings. Actual Opus padding spends
        // the last few bytes without changing the decoded primary or the deadline.
        let bank = if seq + 1 == input.len() { 0 } else { 240 };
        let pad = credit.saturating_sub(bank);
        assert!(used + pad <= MAX_OPUS_PACKET_BYTES);
        let n = main.len();
        main.resize(n + pad, 0);
        opus1::packet::pad(&mut main, n, n + pad).unwrap();
        padding += pad;
        let mut carrier = Vec::with_capacity(used + pad);
        if carries_copy {
            carrier.extend_from_slice(&(main.len() as u16).to_le_bytes());
        }
        carrier.extend_from_slice(&main);
        if carries_copy {
            carrier.extend_from_slice(&packets[seq - 2].backup);
        }
        bytes += carrier.len();
        credit -= pad;
        copies += usize::from(carries_copy);
        packets.push(Frame {
            primary: main,
            backup,
            arrival,
            lost,
            carries_copy,
        });
    }
    assert!(reports.is_empty() && report_debt == 0);
    bytes += report_bytes;
    println!(
        "matched seed={seed} copy={copy} bytes={bytes} reverse={report_bytes} padding={padding} sent_copies={copies}"
    );
    let lookahead = (primary.lookahead_ms() * 48.0).round() as usize * 2;
    (packets, bytes, lookahead)
}

fn screen(
    signal: Signal,
    seed: usize,
    policy: Policy,
    input: &[[f32; FRAME_FLOATS]],
    payload_budget: usize,
    schedule: Option<(&[TraceFrame], &[f64])>,
) {
    let (packets, bytes, lookahead) = match policy {
        Policy::Matched(copy) => transmit_matched(seed, copy, input, schedule.unwrap().0),
        _ => transmit(seed, policy, input, payload_budget),
    };
    if matches!(policy, Policy::Matched(_)) {
        assert_eq!(bytes, payload_budget);
    }
    let mut dec = AudioDecoder::new().unwrap();
    let mut side = AudioDecoder::new().unwrap();
    let mut pcm = [0.0; FRAME_FLOATS];
    let mut last_real = pcm;
    let mut side_pcm = pcm;
    let mut all = Energy::default();
    let mut masked = Energy::default();
    let mut gap = 0;
    let mut lbrr = 0;
    let mut burst_position: usize = 0;
    let mut copy_by_position = [0; 5];
    let mut lbrr_by_position = [0; 5];
    let mut copied = 0;
    let mut late = 0;
    let mut clicks = 0;
    let mut repeats = 0;
    let mut last_hit = None;
    let mut last_window = None;

    for (seq, f) in packets.iter().enumerate() {
        // First fixture W3 mix deadline is 52.5 ms after frame zero begins.
        let due = schedule.map_or((seq + 1) as f64 * FRAME_US + 42_500.0, |(_, due)| due[seq]);
        burst_position = if f.lost { burst_position + 1 } else { 0 };
        // Ingress and decode share the mock clock's nanosecond resolution.
        let on_time = |p: &Frame| !p.lost && (p.arrival * 1000.0).round() <= (due * 1000.0).round();
        let mut have_copy = false;
        let lag = match policy {
            Policy::Copy(lag, _) => Some(lag),
            Policy::Matched(true) => Some(2),
            _ => None,
        };
        if let Some(lag) = lag {
            if packets
                .get(seq + lag)
                .filter(|p| on_time(p))
                .is_some_and(|p| p.carries_copy)
            {
                side.decode_frame(&f.backup, &mut side_pcm).unwrap();
                have_copy = true;
            } else {
                side.decode_plc(&mut side_pcm).unwrap();
            }
        }
        if on_time(f) {
            dec.decode_frame(&f.primary, &mut pcm).unwrap();
            last_real = pcm;
            gap = 0;
        } else {
            late += usize::from(!f.lost);
            gap += 1;
            let next = packets.get(seq + 1).filter(|p| on_time(p));
            let has_lbrr = next.is_some_and(|p| opus1::packet::has_lbrr(&p.primary) == Ok(true));
            if let Some(next) = next {
                dec.decode_fec(&next.primary, &mut pcm).unwrap();
            } else {
                dec.decode_plc(&mut pcm).unwrap();
                if gap >= 4 {
                    let gain = (1.0 - (gap - 3) as f32 * 0.25).max(0.1);
                    pcm.iter_mut().for_each(|s| *s *= gain);
                }
            }
            if has_lbrr {
                lbrr += 1;
                if f.lost {
                    lbrr_by_position[burst_position - 1] += 1;
                }
            } else if have_copy {
                pcm = side_pcm;
                copied += 1;
                if f.lost {
                    copy_by_position[burst_position - 1] += 1;
                }
            } else if policy == Policy::RepeatPitch && gap >= 2 {
                repeat_pitch(&last_real, gap, &mut pcm);
            }
        }
        if seq > 0 {
            let prev = &input[seq - 1][FRAME_FLOATS - lookahead..];
            let current = &input[seq][..FRAME_FLOATS - lookahead];
            all.add(prev, &pcm[..lookahead]);
            all.add(current, &pcm[lookahead..]);
            if f.lost {
                masked.add(prev, &pcm[..lookahead]);
                masked.add(current, &pcm[lookahead..]);
            }
        }
        if matches!(signal, Signal::Pilot) {
            for (i, _) in pcm
                .iter()
                .step_by(2)
                .enumerate()
                .filter(|(_, v)| v.abs() > 0.15)
            {
                let pos = seq * FRAME_SAMPLES + i;
                let window = seq / CLICK_EVERY;
                if last_window != Some(window) {
                    clicks += 1;
                    last_window = Some(window);
                } else if last_hit.is_some_and(|last| pos - last > FRAME_SAMPLES) {
                    repeats += 1;
                }
                last_hit = Some(pos);
            }
        }
    }
    println!("quality {signal:?} seed={seed} {policy:?} payload={:.2} snr={:.2} masked={:.2} lbrr={lbrr} copies={copied} late={late} clicks={clicks} repeats={repeats} lbrr_by_position={lbrr_by_position:?} copy_by_position={copy_by_position:?}",
        bytes as f64 * 8.0 / (FRAMES * 10) as f64, all.snr(), masked.snr());
}

#[test]
#[ignore = "paired synthetic waveform and airtime screens; use release mode"]
fn weak_link_quality() {
    let policies = [
        Policy::Primary,
        Policy::RepeatPitch,
        Policy::Copy(2, 112_000),
        Policy::Copy(3, 112_000),
        Policy::Copy(2, 80_000),
        Policy::Airtime(112_000),
        Policy::Airtime(64_000),
    ];
    for signal in [Signal::Pilot, Signal::Speech, Signal::Music] {
        let input: Vec<_> = (0..FRAMES).map(|seq| signal.frame(seq)).collect();
        let mut reference = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
        let mut buf = [0; MAX_OPUS_PACKET_BYTES];
        let budget = input
            .iter()
            .map(|pcm| reference.encode_frame(pcm, &mut buf).unwrap())
            .sum();
        for seed in [0, 17, 41] {
            let mut order = policies;
            if seed == 17 {
                order.reverse();
            }
            for policy in order {
                screen(signal, seed, policy, &input, budget, None);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "equal-byte W3 burst recovery on independent schedules; use release mode"]
async fn matched_burst_recovery() {
    let mut trace = super::capture_trace(None).await;
    super::paired_timings(&mut trace);
    let mut schedules = Vec::new();
    for seed in [0xb5ad, 0x18e7, 0x9c31] {
        super::run(
            &trace,
            "W3 deadline",
            0.0,
            0.0,
            Link::Burst(seed),
            super::Playout::None,
        );
        let (_, deadlines) = DEADLINES.take().unwrap();
        assert!(deadlines.iter().all(|t| t.is_finite()));
        schedules.push((seed, deadlines));
    }
    for signal in [Signal::Pilot, Signal::Speech, Signal::Music] {
        let input: Vec<_> = (0..FRAMES).map(|seq| signal.frame(seq)).collect();
        let mut enc = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
        let mut wire = [0; MAX_OPUS_PACKET_BYTES];
        let budget = input
            .iter()
            .map(|pcm| enc.encode_frame(pcm, &mut wire).unwrap())
            .sum();
        for (i, (seed, due)) in schedules.iter().enumerate() {
            for round in 0..3 {
                let copy_first = (round + i) % 2 == 1;
                for copy in [copy_first, !copy_first] {
                    screen(
                        signal,
                        *seed,
                        Policy::Matched(copy),
                        &input,
                        budget,
                        Some((&trace, due)),
                    );
                }
            }
        }
    }
}
