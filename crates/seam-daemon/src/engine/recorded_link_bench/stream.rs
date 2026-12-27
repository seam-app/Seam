//! Simulated established links only. SEAM_STREAM_MATRIX=1 runs the full matrix.
//! References below are to beta.5 (ab9ea18), paths relative to crates.
//!
//! seam-net/src/node.rs:337-357 tests fallback, NOT confirmation. udp.rs:
//! 1397-1398 starts both flags false. A false report after true flips at once
//! (node.rs:3591,3610, udp.rs:1179-1183). Without any true report, node.rs:
//! 3280-3289 also needs a ping RTT and 2 s of connection age. UDP freshness
//! is measured at the peer (udp.rs:1147-1157,63). Pings every 250 ms, or
//! immediately on requested recovery (node.rs:46,3233-3252, udp.rs:2440-2449).
//! A true report re-enables UDP. Local silence alone does not switch paths.
//!
//! node.rs:64-67,195-205,313-328,343-354,3426-3495. High priority FIFO
//! (2048, full enqueue fails), one replaceable cumulative motion, low FIFO
//! (256, unused). No UDP pacing on TCP. A write already taken is NOT
//! replaceable. transport.rs:179,749-770,801-819,110 requests 64 KiB,
//! ignores failure, allows 4 s per write. Success disables automatic sizing.
//! https://learn.microsoft.com/en-us/windows/win32/winsock/sio-ideal-send-backlog-query
//! https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/uipc_socket.c#L4604
//! Peer silence 4 s including UDP
//! (node.rs:52,3560). No handshake or reconnect model. 128 KiB sensitivity.
//!
//! Both transports reach MotionReplay via node.rs:929-931,3674-3676 and
//! seam-daemon/src/engine.rs:3172-3176,3985-3994. A button first flushes,
//! catches up to its checkpoint, then injects (3909-3914,4606-4634).
//! seam-core/src/focus.rs:3441-3447 rejects old sequences in a stable epoch.
//! play models serial service after replay. Real injection has 4096 slots,
//! dropping moves and button downs at 3072 (engine.rs:90-94,163-182).
//! Service stress is hypothetical; never extrapolate past that bound.
//!
//! RTO sensitivity, not the actual timer on either computer. Established
//! data, 200 to 400 ms trial bases, a full base then doubled intervals.
//! https://www.rfc-editor.org/rfc/rfc6298#section-5
//! https://learn.microsoft.com/en-us/powershell/module/nettcpip/set-nettcpsetting
//! https://github.com/apple-oss-distributions/xnu/blob/main/bsd/netinet/tcp_timer.c#L824
//! No congestion window, SACK, probes, delayed ACK, partial writes or drain
//! bandwidth. One stream record is accepted atomically. The sender has no
//! scheduling cost. No new sender gate. Costs in us, travel in milliunits.
use super::super::weak_link_bench::{Playback, Setup};
use super::*;
use seam_net::motion_gate::VirtualStream;
use seam_proto::{encode_message, Button, Message};
use std::collections::VecDeque;

mod sender;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    Tcp,
    Udp,
    Switch,
    Click,
}

#[derive(Clone, Copy, Debug)]
enum Direction {
    Forward,
    Split,
    Ack,
}

#[derive(Clone, Copy)]
struct Case<'a> {
    s: &'a Schedule,
    route: Route,
    direction: Direction,
    rtt: u64, // zero uses ordered echo samples
    kib: usize,
    timer: u64,
    cost: u64,
    slow_after: Option<u64>,
}

impl<'a> Case<'a> {
    fn new(s: &'a Schedule) -> Self {
        Self {
            s,
            route: Route::Tcp,
            direction: Direction::Forward,
            rtt: 3000,
            kib: 64,
            timer: 0,
            cost: 0,
            slow_after: None,
        }
    }

    fn delay(self, h: Hand, t: u64) -> u64 {
        if self.slow_after.is_some_and(|at| t < at) {
            return 1500;
        }
        if self.rtt != 0 {
            return self.rtt / 2;
        }
        let d = &self.s.delays;
        d[(h.variant as usize * d.len() / VARIANTS as usize + (t / self.s.step) as usize) % d.len()]
            .max(1)
    }

    fn target(self) -> Hole {
        *self.s.holes.iter().max_by_key(|g| g.length).unwrap()
    }

    fn window(self, g: Hole) -> (u64, u64, u64) {
        let end = g.start + g.length;
        let mid = match self.direction {
            Direction::Forward => end,
            Direction::Split => g.start + g.length / 2,
            Direction::Ack => g.start,
        };
        (g.start, mid, end)
    }

    // For the path-change experiment only UDP stalls. Assume the last
    // successful receive at gap onset, a phased peer ping, working TCP
    // and a delayed datagram at gap end triggering a recovery ping.
    fn switch(self, h: Hand) -> (u64, u64) {
        let g = self.target();
        let end = g.start + g.length;
        let report = g.start + 2 * SECOND + h.variant * 250_000 / VARIANTS;
        if report >= end {
            return (0, 0);
        }
        (report + self.delay(h, report), end + self.delay(h, end))
    }
}

#[derive(Clone, Copy)]
struct Record {
    at: u64,
    bytes: usize,
    packet: Option<Packet>,
}

impl Record {
    fn new(at: u64, msg: Message, packet: Option<Packet>) -> Self {
        // One final chunk byte, Noise tag, two-byte ciphertext length.
        Self {
            at,
            bytes: encode_message(&msg).unwrap().len() + 1 + 16 + 2,
            packet,
        }
    }
    fn movement(self) -> bool {
        matches!(
            self.packet,
            Some(Packet {
                lane: Lane::Motion,
                ..
            })
        )
    }
}

#[derive(Default)]
struct Input {
    records: Vec<Record>,
    received: Vec<Packet>,
    times: Vec<u64>,
    buttons: Vec<Packet>,
    tcp_count: usize,
    coalesced: u64,
    retry_extra: u64,
    first_udp: u64,
    late_udp: u64,
    longest_tcp_gap: u64,
    timeout: bool,
}

fn input(c: Case, h: Hand) -> Input {
    let g = c.target();
    let (off, on) = c.switch(h);
    let tcp = |t| c.route == Route::Tcp || (c.route == Route::Switch && (off..on).contains(&t));
    let mut x = Input::default();
    x.times.push(0);
    let mut m = Motion {
        epoch: 1,
        seq: 0,
        cum_dx: 0.,
        cum_dy: 0.,
    };
    for t in (h.phase..c.s.end).step_by(h.interval as usize) {
        if h.moving(t).is_none() {
            continue;
        }
        x.times.push(t);
        m.seq += 1;
        m.cum_dx += h.interval as f64;
        if tcp(t) {
            x.tcp_count += 1;
            x.records.push(Record::new(
                t,
                Message::Motion(m),
                Some(Packet {
                    motion: m,
                    hand_us: t,
                    arrival_us: 0,
                    lane: Lane::Motion,
                    press: 0,
                }),
            ));
        }
    }
    // Three independent button-down checkpoints, no drag or release state.
    let end = g.start + g.length;
    let presses = if c.route == Route::Click {
        [g.start + g.length / 2, end + 50_000, end + 500_000]
    } else {
        [
            SECOND / 2,
            g.start + g.length / 2,
            g.start + g.length + 1000,
        ]
    };
    for (i, t) in presses.into_iter().enumerate() {
        let seq = x.times.partition_point(|&a| a <= t) - 1;
        let motion = Motion {
            seq: seq as u64,
            cum_dx: (seq as u64 * h.interval) as f64,
            ..m
        };
        let p = Packet {
            motion,
            hand_us: t,
            arrival_us: 0,
            lane: Lane::Stream,
            press: i as u32,
        };
        x.buttons.push(p);
        x.records.push(Record::new(
            t,
            Message::MouseButton {
                epoch: 1,
                motion_seq: motion.seq,
                cum_dx: motion.cum_dx,
                cum_dy: 0.,
                button: Button::Left,
                down: true,
                hops: 0,
            },
            Some(p),
        ));
    }
    // Nominal heartbeat traffic. The peer's incoming ping is half a
    // period out of phase. No other control or clipboard load.
    for t in (0..c.s.end).step_by(125_000) {
        let msg = if t % 250_000 == 0 {
            Message::Ping {
                t,
                udp_rx_seen: false,
            }
        } else {
            Message::Pong {
                t,
                udp_rx_seen: false,
            }
        };
        x.records.push(Record::new(t, msg, None))
    }
    x.records.sort_by_key(|r| r.at);
    if c.route != Route::Tcp {
        let mut last = 0;
        let mut i = 0;
        // Keep pacing phase across a switch. Classify at the last capture.
        send(c.s.end, h, |sent, p| {
            if tcp(p.map_or(sent, |p| p.capture)) {
                return;
            }
            let mut at = sent + c.delay(h, sent);
            while i < c.s.holes.len() && c.s.holes[i].start + c.s.holes[i].length <= at {
                i += 1
            }
            if let Some(&gap) = c.s.holes.get(i) {
                let (start, mid, _) = c.window(gap);
                if (start..mid).contains(&at) {
                    at = mid + (at - start) * gap.span / (mid - start);
                    if p.is_some() && off != 0 {
                        x.late_udp += 1
                    }
                }
            }
            last = last.max(at);
            if off != 0 && sent >= on && p.is_some() && x.first_udp == 0 {
                x.first_udp = sent
            }
            let (lane, hand_us, motion) = match p {
                Some(v) => (
                    Lane::Motion,
                    v.capture,
                    Motion {
                        seq: v.seq,
                        cum_dx: v.travel as f64,
                        ..m
                    },
                ),
                None => (Lane::Keepalive, sent, m),
            };
            x.received.push(Packet {
                lane,
                hand_us,
                motion,
                arrival_us: last,
                press: 0,
            });
        });
    }
    x
}

// Delivery gap is specified at the receiver. With a retransmission timer
// (model), lose the first affected segment. Later records cannot pass it.
// Do not restart backoff for a gap already covered by the outstanding loss.
fn retry(c: Case, anchor: u64, flight: u64, end: u64) -> u64 {
    if c.timer == 0 {
        return end;
    }
    // RFC 6298 5.1, 5.3 and 5.5. The last advancing ACK restarts
    // the timer. With no earlier outstanding data use the send time.
    // Model the same forward flight on every attempt of this segment.
    let mut t = anchor + c.timer + flight;
    let mut interval = 2 * c.timer;
    while t < end
        || c.s.holes.iter().any(|&g| {
            let (a, b, _) = c.window(g);
            (a..b).contains(&t)
        })
    {
        t += interval;
        interval *= 2;
    }
    t
}

fn transmit(c: Case, h: Hand, x: &mut Input) {
    transmit_with(c, h, x, &mut sender::Writer::default());
}

fn transmit_with(c: Case, h: Hand, x: &mut Input, writer: &mut sender::Writer) {
    let mut stream = VirtualStream::<Record>::new(c.kib * 1024);
    stream.ack_delay(c.delay(h, 0));
    let mut arrivals = VecDeque::<u64>::new();
    let mut acks = VecDeque::<u64>::new();
    let mut hi = VecDeque::new();
    let mut writing: Option<Record> = None;
    let mut slot = None;
    let mut records = x.records.iter().copied().peekable();
    let (mut i, mut j) = (0, 0);
    let target = c.target();
    let mut blocked_at = None;
    let mut last_rx = 0;
    // Predicted cumulative ACK for all preceding writes, including those
    // still in flight at the instant a lost segment is written.
    let mut preceding_ack = 0;
    let mut release = 0;
    let mut last = 0;
    loop {
        let now = records
            .peek()
            .map_or(u64::MAX, |r| r.at)
            .min(arrivals.front().copied().unwrap_or(u64::MAX))
            .min(acks.front().copied().unwrap_or(u64::MAX))
            .min(writer.wake);
        if now == u64::MAX {
            break;
        }
        // Censor before extrapolating across teardown. A 4-6 s TCP gap
        // requires continuing UDP liveness (node.rs:3720-3735). The write
        // timeout starts at the socket, not in the high-priority queue.
        if now - last_rx >= 6 * SECOND || blocked_at.is_some_and(|t| now - t >= 4 * SECOND) {
            x.timeout = true;
            return;
        }
        let back = c.delay(h, now);
        let mut ack = now + back;
        stream.ack_delay(back);
        if c.route != Route::Switch {
            while j < c.s.holes.len() && c.s.holes[j].start + c.s.holes[j].length <= ack {
                j += 1
            }
            if let Some(&g) = c.s.holes.get(j) {
                let (_, mid, end) = c.window(g);
                stream.ack_hole(mid, end);
                if (mid..end).contains(&ack) {
                    ack = end
                }
            }
        }
        while let Some(r) = stream.pop(now) {
            x.longest_tcp_gap = x.longest_tcp_gap.max(now - last_rx);
            last_rx = now;
            assert_eq!(arrivals.pop_front(), Some(now));
            acks.push_back(ack.max(acks.back().copied().unwrap_or(0)));
            if let Some(mut p) = r.packet {
                p.arrival_us = now;
                x.received.push(p)
            }
        }
        while acks.front().is_some_and(|&a| a <= now) {
            acks.pop_front();
        }
        stream.outstanding(now);
        while records.peek().is_some_and(|r| r.at == now) {
            let r = records.next().unwrap();
            if r.movement() {
                x.coalesced += u64::from(slot.replace(r).is_some())
            } else {
                assert!(hi.len() < 2048);
                hi.push_back(r)
            }
        }
        writer.wake = u64::MAX;
        while let Some(r) = writing
            .take()
            .or_else(|| hi.pop_front())
            .or_else(|| writer.choose(&mut slot, stream.outstanding(now), now))
        {
            // A blocked write retains this record even when the slot changes.
            if stream.outstanding(now) + r.bytes > c.kib * 1024 {
                blocked_at.get_or_insert(now);
                writing = Some(r);
                break;
            }
            blocked_at = None;
            let raw = writer.drain(now, r.bytes) + c.delay(h, now);
            let ready = raw.max(last);
            let mut at = ready;
            if c.route != Route::Switch {
                while i < c.s.holes.len() && c.window(c.s.holes[i]).1 <= raw {
                    i += 1
                }
                if let Some(&g) = c.s.holes.get(i) {
                    let (start, mid, _) = c.window(g);
                    if (start..mid).contains(&raw) {
                        if release < mid {
                            release = retry(c, now.max(preceding_ack), raw - now, mid)
                        }
                        if g.start == target.start {
                            x.retry_extra = release - mid
                        }
                        let span = if c.timer == 0 {
                            (raw - start) * g.span / (mid - start)
                        } else {
                            0
                        };
                        at = ready.max(release + span);
                        stream.hole(start, at);
                    }
                }
            }
            if c.timer != 0 {
                let mut ack_at = at + c.delay(h, at);
                let n = c.s.holes.partition_point(|g| g.start + g.length <= ack_at);
                if let Some(&gap) = c.s.holes.get(n) {
                    let (_, from, to) = c.window(gap);
                    if (from..to).contains(&ack_at) {
                        ack_at = to
                    }
                }
                preceding_ack = preceding_ack.max(ack_at);
            }
            assert!(stream.send(r, r.bytes, ready));
            writer.written(r, now, &mut slot);
            arrivals.push_back(at);
            last = at;
        }
    }
    assert!(writing.is_none() && slot.is_none() && hi.is_empty() && arrivals.is_empty());
    x.received.sort_by_key(|p| p.arrival_us);
}

const NA: u64 = u64::MAX;
const FIELDS:&str="end_us plus100_us plus250_us plus500_us plus1000_us plus2000_us recovery_us stale frozen step_milli press0_us press1_us press2_us wrong0 wrong1 wrong2 peak_us silence_us other_path_us replay_inject_us retry_extra_us coalesced tcp_moves fallback_us resume_us late_udp max_queue peak_after_us tcp_gap_us udp_before_0_us udp_before_1_us udp_before_2_us";
type Row = [u64; 32];

fn last_seq(d: &Playback, t: u64) -> usize {
    let i = d.shown.partition_point(|p| p.shown_us <= t);
    if i == 0 {
        0
    } else {
        d.shown[i - 1].motion.seq as usize
    }
}

fn check_end(x: &Input, d: &Playback) {
    assert_eq!(
        last_seq(d, u64::MAX) + 1,
        x.times.len(),
        "lost final position"
    )
}

// Snapshot at the exact end is left-sided (before a simultaneous drain).
// Other samples include all completions through that tick. During rest,
// age is undefined. A fresh stroke starts with zero age. Recovery is
// first moving tick within normal one-way delay plus one report period,
// service and 0.5 ms allowance, before rest, next hole or end of run.
fn measure_stream(c: Case, h: Hand, x: &Input, d: &Playback) -> Row {
    let g = c.target();
    let end = g.start + g.length;
    let mut row = [0; 32];
    let age = |t: u64| {
        h.moving(t)
            .map(|start| t - x.times[last_seq(d, t)].max(start))
    };
    for (k, offset) in [0, 100_000, 250_000, 500_000, SECOND, 2 * SECOND]
        .into_iter()
        .enumerate()
    {
        let t = end + offset;
        row[k] = if offset == 0 {
            h.moving(t - 1)
                .map_or(NA, |start| t - start.max(x.times[last_seq(d, t - 1)]))
        } else {
            age(t).unwrap_or(NA)
        }
    }
    let stop =
        c.s.holes
            .iter()
            .find(|q| q.start >= end)
            .map_or(c.s.end, |q| q.start);
    row[6] = NA;
    if h.moving(end - 1).is_some() {
        for t in (end..stop).step_by(1000) {
            let Some(a) = age(t) else { break };
            if a <= c.delay(h, t) + h.interval + c.cost + 500 {
                row[6] = t - end;
                break;
            }
        }
    }
    // Count completed stale calls, including simultaneous calls between frames.
    // Only the marked gap's pre-end positions are counted.
    for p in &d.shown {
        let captured = x.times[p.motion.seq as usize];
        if p.shown_us >= end && captured < end && p.shown_us - captured > 50_000 {
            row[7] += 1
        }
    }
    let mut prev = 0;
    let mut previous_frame = 0;
    for n in 0.. {
        let t = h.frame + n * SECOND / 60;
        let seq = last_seq(d, t);
        let step = (seq - prev) as u64 * h.interval;
        row[9] = row[9].max(step);
        if t < c.s.end && n > 0 && step == 0 && h.moving(t).is_some_and(|a| a <= previous_frame) {
            row[8] += 1
        }
        prev = seq;
        previous_frame = t;
        if t >= c.s.end && seq + 1 == x.times.len() {
            break;
        }
    }
    assert_eq!(d.presses.len(), 3);
    // play flushes every earlier motion and applies the checkpoint before
    // the button. Stable packet order disambiguates zero-cost equal stamps.
    let mut newest = 0;
    let mut outstanding = 0usize;
    let mut applied = 0;
    for p in &x.received {
        if matches!(p.lane, Lane::Keepalive) {
            continue;
        }
        while applied < d.shown.len() && d.shown[applied].shown_us < p.arrival_us {
            applied += 1
        }
        if p.motion.seq > newest {
            newest = p.motion.seq;
            outstanding += 1;
        }
        row[26] = row[26].max(outstanding.saturating_sub(applied) as u64);
        if matches!(p.lane, Lane::Stream) {
            let k = p.press as usize;
            assert_eq!(d.presses[k].0, p.press);
            row[10 + k] = d.presses[k].1 - x.buttons[k].hand_us;
            row[13 + k] = u64::from(newest != p.motion.seq);
        }
    }
    // Partition the peak age on the 1 ms moving grid. The newest arrived
    // capture is the lower bound. Intersections with forward silence,
    // remaining path time (base delay, pacing, ACK blocking, RTO), and
    // replay/service sum to that same sample's age, per phase.
    let (mut n, mut seq) = (0, 0);
    let mut shown = 0;
    for t in (0..c.s.end).step_by(1000) {
        while n < x.received.len() && x.received[n].arrival_us <= t {
            let p = x.received[n];
            if !matches!(p.lane, Lane::Keepalive) {
                seq = seq.max(p.motion.seq as usize)
            }
            n += 1
        }
        let Some(start) = h.moving(t) else { continue };
        while shown < d.shown.len() && d.shown[shown].shown_us <= t {
            shown += 1;
        }
        let applied = if shown == 0 {
            0
        } else {
            d.shown[shown - 1].motion.seq as usize
        };
        let a = t - start.max(x.times[applied]);
        if t >= end {
            row[27] = row[27].max(a)
        }
        if a > row[16] {
            let base = x.times[seq].max(start);
            let silence =
                c.s.holes
                    .iter()
                    .map(|&gap| {
                        let (from, to, _) = c.window(gap);
                        t.min(to).saturating_sub(base.max(from))
                    })
                    .sum::<u64>();
            row[16] = a;
            row[17] = silence;
            row[18] = t - base - silence;
            row[19] = a - (t - base);
        }
    }
    row[20] = x.retry_extra;
    row[21] = x.coalesced;
    row[22] = x.tcp_count as u64;
    let (off, _) = c.switch(h);
    row[23] = if c.route == Route::Switch && off != 0 {
        off - g.start
    } else {
        NA
    };
    row[24] = if x.first_udp != 0 {
        x.first_udp - end
    } else {
        NA
    };
    row[25] = x.late_udp;
    row[28] = x.longest_tcp_gap;
    row[29..].fill(NA);
    if c.route == Route::Click {
        // First actual post-gap UDP movement, excluding positions
        // provided by a stream checkpoint or delayed pre-gap reports.
        let first = d.shown.iter().find(|p| {
            x.times[p.motion.seq as usize] >= end
                && !x.buttons.iter().any(|b| b.motion.seq == p.motion.seq)
        });
        if let Some(p) = first {
            for (k, &(_, at)) in d.presses.iter().enumerate() {
                row[29 + k] = at.saturating_sub(p.shown_us.max(x.buttons[k].hand_us));
            }
        }
    }
    row
}

fn simulate(c: Case, h: Hand) -> Row {
    let mut x = input(c, h);
    transmit(c, h, &mut x);
    if x.timeout {
        return [NA; 32];
    }
    let d = play(
        &x.received,
        Setup {
            call_cost_us: c.cost,
            ..Setup::from(Tuning::default())
        },
    );
    check_end(&x, &d);
    measure_stream(c, h, &x, &d)
}

// Median[min,max;n]. n excludes idle snapshots, absent changes of
// path and censored recoveries. A dash means no eligible sample.
fn table_stream(c: Case, rate: u64, rests: bool) {
    let rows: Vec<_> = (0..VARIANTS)
        .map(|v| simulate(c, Hand::new(rate, rests, v)))
        .collect();
    print!(
        "STREAM {} {:?} {:?} {} {} {} {} {} {}",
        c.s.case,
        c.route,
        c.direction,
        c.rtt,
        c.kib,
        c.timer,
        c.cost,
        rate,
        if rests { "rests" } else { "steady" }
    );
    print!(" {}", rows.iter().filter(|r| r[16] == NA).count());
    assert_eq!(FIELDS.split_whitespace().count(), rows[0].len());
    for (j, _) in rows[0].iter().enumerate() {
        let mut col: Vec<_> = rows.iter().map(|r| r[j]).filter(|&v| v != NA).collect();
        col.sort_unstable();
        let n = col.len();
        if n == 0 {
            print!(" -")
        } else {
            print!(
                " {}[{},{},{}]",
                (col[(n - 1) / 2] + col[n / 2]) / 2,
                col[0],
                col[n - 1],
                n
            )
        }
    }
    println!()
}

fn silence(length: u64) -> Schedule {
    let mut s = constant(length);
    s.end += 3 * SECOND;
    s.delays = parse(DATA).pop().unwrap().delays;
    s
}

#[test]
fn one_second_by_hand() {
    let s = silence(SECOND);
    let c = Case::new(&s);
    let h = Hand::new(125, false, 0);
    let mut x = input(c, h);
    transmit(c, h, &mut x);
    // Reports at 992, 1000, ..., 1992 ms. Last before the gap arrives
    // at 993.5 ms. At 2 s all 125 held reports and the midpoint button
    // arrive. Checkpoint 188 is the report at 1496 ms. No socket pressure.
    let held: Vec<_> = x
        .received
        .iter()
        .filter(|p| p.arrival_us == 2 * SECOND)
        .collect();
    assert_eq!(held.len(), 126);
    assert_eq!(held[63].motion.seq, 188);
    assert!(matches!(held[63].lane, Lane::Stream));
    assert_eq!(x.coalesced, 0);
    let d = play(&x.received, Tuning::default());
    check_end(&x, &d);
    let r = measure_stream(c, h, &x, &d);
    assert_eq!(r[0], 1_008_000);
    assert_eq!(&r[10..16], &[1500, 500_000, 1500, 0, 0, 0]);
    assert_eq!(r[16], r[17] + r[18] + r[19]);
    assert_eq!(
        Record::new(0, Message::Motion(held[0].motion), None).bytes,
        38
    );
    assert_eq!(
        Record::new(0, Message::Motion(held[63].motion), None).bytes,
        39
    );
}

#[test]
#[should_panic(expected = "lost final position")]
fn broken_stream_loses_travel() {
    let s = silence(SECOND);
    let c = Case::new(&s);
    let h = Hand::new(125, false, 0);
    let mut x = input(c, h);
    transmit(c, h, &mut x);
    x.received.pop();
    check_end(&x, &play(&x.received, Tuning::default()));
}

#[test]
fn full_socket_and_switch() {
    let s = silence(2 * SECOND);
    let c = Case::new(&s);
    let h = Hand::new(1000, false, 0);
    let r = simulate(c, h);
    assert!(r[21] > 0);
    assert_eq!(r[14], 0);
    assert_eq!(simulate(Case { kib: 128, ..c }, h)[21], 0);
    let s = silence(3_500_000);
    let r = simulate(
        Case {
            route: Route::Switch,
            ..Case::new(&s)
        },
        h,
    );
    assert_eq!(r[23], 2_001_500);
    assert!(r[24] < 6000 && r[25] > 0);
}

#[test]
fn matrix() {
    if std::env::var("SEAM_STREAM_MATRIX").as_deref() != Ok("1") {
        println!("skipped: set SEAM_STREAM_MATRIX=1 for the reliable stream matrix");
        return;
    }
    println!("Simulated stream, positive timer = with retransmission timer (model, sensitivity). Cases >=300 constructed. Click press columns 0/1/2 = midpoint,+50ms,+500ms. TCP gap >=4s needs other liveness. RTT 0 = echo samples. Cost >0 = assumed serial service. QUEUE >=3072 outside model.");
    println!(
        "COLUMNS case route direction rtt_us kib timer_us cost_us rate hand timeouts {FIELDS}"
    );
    for rate in [125, 250, 500, 1000] {
        for rests in [false, true] {
            for s in [300_000, SECOND, 2 * SECOND].map(silence) {
                for rtt in [3000, 43000] {
                    for timer in [
                        0, 200_000, 225_000, 250_000, 275_000, 300_000, 350_000, 400_000,
                    ] {
                        if !matches!(timer, 0 | 200_000 | 300_000)
                            && (rests || rate != 1000 || rtt != 3000)
                        {
                            continue;
                        }
                        table_stream(
                            Case {
                                route: Route::Click,
                                rtt,
                                timer,
                                ..Case::new(&s)
                            },
                            rate,
                            rests,
                        )
                    }
                }
            }
            let recorded = parse(DATA).into_iter().filter(|s| s.case != 2);
            for s in [SECOND, 1_500_000, 2 * SECOND]
                .map(silence)
                .into_iter()
                .chain(recorded)
            {
                for rtt in [0, 3000, 43000] {
                    for direction in [Direction::Forward, Direction::Split, Direction::Ack] {
                        let c = Case {
                            rtt,
                            direction,
                            ..Case::new(&s)
                        };
                        table_stream(
                            Case {
                                route: Route::Udp,
                                ..c
                            },
                            rate,
                            rests,
                        );
                        for timer in [0, 200_000, 300_000] {
                            if timer != 0 && matches!(direction, Direction::Ack) {
                                continue;
                            }
                            table_stream(Case { timer, ..c }, rate, rests);
                            if s.case >= 1000 {
                                table_stream(
                                    Case {
                                        timer,
                                        kib: 128,
                                        ..c
                                    },
                                    rate,
                                    rests,
                                )
                            }
                        }
                        // Isolate service cost from the RTO and capacity sweeps.
                        if matches!(direction, Direction::Forward) && rtt == 3000 {
                            for cost in [50, 200, 1000, 2000] {
                                table_stream(Case { cost, ..c }, rate, rests)
                            }
                        }
                    }
                }
            }
            for s in [2 * SECOND, 2_500_000, 3 * SECOND, 3_500_000].map(silence) {
                for rtt in [3000, 43000] {
                    table_stream(
                        Case {
                            route: Route::Switch,
                            rtt,
                            ..Case::new(&s)
                        },
                        rate,
                        rests,
                    )
                }
            }
        }
    }
}

#[test]
fn retry_after_last_new_ack() {
    let mut s = silence(SECOND);
    s.holes[0].start = 0;
    for (timer, expected) in [(300_000, 2_100_000), (200_000, 1_400_000)] {
        let c = Case {
            timer,
            ..Case::new(&s)
        };
        // Last ACK at zero. 300, 900, 2100 or 200, 600, 1400 ms.
        assert_eq!(retry(c, 0, 0, SECOND), expected);
    }
}

// Isolate one hole so that another burst does not obscure the +500 ms
// checkpoint. Across the 1848 gaps returned by derive_schedule.read(e1..e4),
// sort (length, span) ascending, take nearest ranks 50%, 99%, 100%.
// All three came from e4. Synthetic lengths reuse only the median hole's
// measured release span. Within a span arrival times are interpolated.
// Click has UDP motion and one ordered stream for the three checkpoints.
// The TCP loss model affects only that stream. The UDP original still arrives.
#[test]
fn held_and_lost_presses() {
    if std::env::var("SEAM_STREAM_SWEEP").as_deref() != Ok("1") {
        println!("skipped: set SEAM_STREAM_SWEEP=1 for isolated held/lost press sensitivity");
        return;
    }
    println!("Held = timer zero, lost = positive timer (model, sensitivity). Case in us. The last three lengths are constructed. Presses at midpoint, +50 ms and +500 ms.");
    println!(
        "COLUMNS case route direction rtt_us kib timer_us cost_us rate hand timeouts {FIELDS}"
    );
    for (length, span) in [
        (100_641, 2205),
        (113_173, 1541),
        (126_189, 3725),
        (300_000, 2205),
        (SECOND, 2205),
        (2 * SECOND, 2205),
    ] {
        let mut s = silence(length);
        s.case = length;
        s.holes[0].span = span;
        for timer in [
            0, 200_000, 225_000, 250_000, 275_000, 300_000, 350_000, 400_000,
        ] {
            let c = Case {
                route: Route::Click,
                timer,
                ..Case::new(&s)
            };
            table_stream(c, 1000, false);
        }
    }
}
