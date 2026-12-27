//! Paired virtual-time fallback motion. SEAM_SENDER_MATRIX=1 prints
//! each block as it finishes. Same hand, receiver and stream for all rules.
//! A keeps beta.5's started write plus one slot. B limits the stream's
//! unacknowledged bytes including control, but never blocks control.
//! C is MotionGate without an RTT hint. ACK events are visible immediately.
//! A bandwidth limit serializes encrypted records before propagation. No
//! additional IP headers, delayed ACK, reverse bottleneck or congestion window.

use super::*;
use seam_net::motion_gate::MotionGate;
use std::io::Write;

#[derive(Clone, Copy, Debug, Default)]
enum Policy {
    #[default]
    A,
    B(usize),
    C,
}

pub(super) struct Writer {
    policy: Policy,
    gate: MotionGate,
    pub(super) wake: u64,
    kbps: u64,
    free: u64,
    sends: Vec<u64>,
}

impl Default for Writer {
    fn default() -> Self {
        Self {
            policy: Policy::A,
            gate: MotionGate::default(),
            wake: u64::MAX,
            kbps: 0,
            free: 0,
            sends: Vec::new(),
        }
    }
}

impl Writer {
    pub(super) fn choose(
        &mut self,
        slot: &mut Option<Record>,
        used: usize,
        now: u64,
    ) -> Option<Record> {
        let r = slot.as_ref()?;
        match self.policy {
            Policy::A => {}
            Policy::B(kib) => {
                if used + r.bytes > kib * 1024 {
                    return None;
                }
            }
            Policy::C => {
                let m = r.packet.unwrap().motion;
                self.gate.offer(m, r.at);
                self.gate.outstanding(used, now);
                let Some(next) = self.gate.next(now) else {
                    self.wake = self.gate.next_check(now).expect("pending motion");
                    assert!(self.wake > now);
                    return None;
                };
                assert_eq!(next, m);
            }
        }
        slot.take()
    }

    pub(super) fn written(&mut self, r: Record, now: u64, slot: &mut Option<Record>) {
        if r.movement() {
            self.sends.push(now);
            if matches!(self.policy, Policy::C) {
                self.gate.sent(r.bytes, now)
            }
        } else if matches!(self.policy, Policy::C) {
            self.gate.sent_other(r.bytes);
            if let Some(p) = r.packet {
                self.gate.checkpoint(p.motion);
                if slot.is_some_and(|v| v.packet.unwrap().motion.seq <= p.motion.seq) {
                    *slot = None;
                }
            }
        }
    }

    pub(super) fn drain(&mut self, now: u64, bytes: usize) -> u64 {
        if self.kbps == 0 {
            return now;
        }
        self.free = self.free.max(now) + (bytes as u64 * 8000).div_ceil(self.kbps);
        self.free
    }
}

fn sample(seq: u64) -> Record {
    let motion = Motion {
        epoch: 1,
        seq,
        cum_dx: seq as f64,
        cum_dy: 0.,
    };
    Record::new(
        seq * 1000,
        Message::Motion(motion),
        Some(Packet {
            lane: Lane::Motion,
            motion,
            arrival_us: 0,
            hand_us: seq * 1000,
            press: 0,
        }),
    )
}

#[test]
fn fixed_bytes_and_wire_clock() {
    let mut w = Writer {
        policy: Policy::B(1),
        kbps: 256,
        ..Default::default()
    };
    let mut slot = Some(sample(1));
    assert_eq!(slot.unwrap().bytes, 38);
    assert!(w.choose(&mut slot, 987, 1000).is_none());
    slot = Some(sample(2));
    assert_eq!(w.choose(&mut slot, 986, 2000).unwrap().at, 2000);
    // 40 bytes = 320 bits = 1250 us, then 20 bytes need another 625 us.
    assert_eq!(w.drain(1000, 40), 2250);
    assert_eq!(w.drain(1100, 20), 2875);
    assert_eq!(w.drain(4000, 20), 4625);
}

fn check_learning(w: &mut Writer) {
    // One 3 ms observation sets a 5 ms horizon. Four further reports
    // outstanding at 4,5,6,7 ms. At 9 ms the oldest reaches that age.
    for (seq, used) in [(1, 0), (4, 0), (5, 38), (6, 76), (7, 114)] {
        let mut slot = Some(sample(seq));
        let r = w.choose(&mut slot, used, seq * 1000).unwrap();
        w.written(r, seq * 1000, &mut slot)
    }
    let mut slot = Some(sample(9));
    assert!(
        w.choose(&mut slot, 152, 9000).is_none(),
        "gate admitted stale backlog"
    );
    slot = Some(sample(12));
    assert_eq!(w.choose(&mut slot, 0, 12000).unwrap().at, 12000);
}

#[test]
fn learning_budget() {
    check_learning(&mut Writer {
        policy: Policy::C,
        ..Default::default()
    });
}

#[test]
#[should_panic(expected = "gate admitted stale backlog")]
fn bypass_is_detected() {
    check_learning(&mut Writer::default());
}

const N: usize = 15;
type Observation = [u64; N];
const HEAD:&str="plus100_us plus250_us plus500_us plus1000_us plus2000_us recovery_us peak_us stale frozen step_milli quiet_us mid_us after_us sends_per_s max_gap_us";

fn run(c: Case, policy: Policy, kbps: u64, rate: u64, v: u64) -> Observation {
    let mut h = Hand::new(rate, false, v);
    if c.slow_after.is_some() {
        h.rest_phase = Some(0)
    }
    let mut x = input(c, h);
    let mut w = Writer {
        policy,
        kbps,
        ..Default::default()
    };
    transmit_with(c, h, &mut x, &mut w);
    assert!(!x.timeout, "teardown outside matrix");
    let d = play(
        &x.received,
        Setup {
            call_cost_us: c.cost,
            ..Setup::from(Tuning::default())
        },
    );
    check_end(&x, &d);
    let m = measure_stream(c, h, &x, &d);
    assert_eq!(&m[13..16], &[0, 0, 0]);
    assert!(m[26] < 3072);
    let hz = w.sends.len() as u64 * SECOND / ((x.times.len() as u64 - 1) * h.interval);
    let gap = w
        .sends
        .windows(2)
        .filter(|z| h.moving(z[1]).is_some_and(|start| start <= z[0]))
        .map(|z| z[1] - z[0])
        .max()
        .unwrap_or(0);
    [
        m[1], m[2], m[3], m[4], m[5], m[6], m[16], m[7], m[8], m[9], m[10], m[11], m[12], hz, gap,
    ]
}

// Print absolute median and range, then paired candidate minus A and
// number of worse phases. A missing recovery is censored, not zero.
// Lost and gained recoveries are printed independently of numeric pairs.
fn summary(mut values: Vec<i64>) -> String {
    if values.is_empty() {
        return "-".into();
    }
    values.sort_unstable();
    let n = values.len();
    let twice = values[n / 2] + values[(n - 1) / 2];
    format!(
        "{}[{},{},{}]",
        twice as f64 / 2.,
        values[0],
        values[n - 1],
        n
    )
}

fn block(label: &str, c: Case, rate: u64, kbps: u64) {
    let mut base = Vec::new();
    for policy in [
        Policy::A,
        Policy::B(1),
        Policy::B(2),
        Policy::B(4),
        Policy::B(8),
        Policy::C,
    ] {
        let obs: Vec<_> = (0..VARIANTS)
            .map(|v| run(c, policy, kbps, rate, v))
            .collect();
        if matches!(policy, Policy::A) {
            base.clone_from(&obs)
        }
        let mut lost = 0;
        let mut gained = 0;
        let mut fields = String::new();
        for j in 0..N {
            let mut delta = vec![];
            let mut absolute = vec![];
            let mut worse = 0;
            for (a, b) in base.iter().zip(&obs) {
                if b[j] != NA {
                    absolute.push(b[j] as i64)
                }
                if a[j] == NA || b[j] == NA {
                    if j == 5 {
                        lost += usize::from(a[j] != NA);
                        gained += usize::from(b[j] != NA);
                    }
                    continue;
                }
                let change = b[j] as i64 - a[j] as i64;
                delta.push(change);
                worse += usize::from(match j {
                    0..=6 | 10..=12 | 14 => change > 500,
                    8 => change > 10,
                    13 => change < 0,
                    _ => change > 0,
                });
            }
            fields.push_str(&format!(
                " {} {} {worse}",
                summary(absolute),
                summary(delta)
            ));
        }
        println!(
            "PAIR {label} {} {:?} {} {} {} {} {} {rate} {policy:?} {lost} {gained}{fields}",
            c.s.case, c.direction, c.rtt, c.kib, c.timer, c.cost, kbps
        );
    }
    std::io::stdout().flush().unwrap();
}

fn clean() -> Schedule {
    let mut s = silence(SECOND);
    s.holes[0].length = 0;
    s.case = 0;
    s
}

#[test]
fn paired_matrix() {
    if std::env::var("SEAM_SENDER_MATRIX").as_deref() != Ok("1") {
        println!("skipped: set SEAM_SENDER_MATRIX=1 for paired sender comparison");
        return;
    }
    println!("METRICS {HEAD}");
    let dirs = [Direction::Forward, Direction::Ack, Direction::Split];
    for s in parse(DATA).into_iter().filter(|s| s.case != 2) {
        for kib in [64, 128] {
            for direction in dirs {
                block(
                    "a",
                    Case {
                        direction,
                        kib,
                        rtt: 0,
                        ..Case::new(&s)
                    },
                    1000,
                    0,
                )
            }
        }
    }
    for length in [SECOND, 1_500_000, 2 * SECOND] {
        let s = silence(length);
        for kib in [64, 128] {
            for direction in dirs {
                for cost in [0, 50, 200, 500] {
                    block(
                        "b",
                        Case {
                            direction,
                            kib,
                            cost,
                            ..Case::new(&s)
                        },
                        1000,
                        0,
                    )
                }
            }
        }
    }
    for rtt in [3000, 43000, 64000, 100000, 150000, 300000] {
        for rate in [125, 250, 500, 1000] {
            block(
                "c",
                Case {
                    rtt,
                    ..Case::new(&clean())
                },
                rate,
                0,
            )
        }
        for direction in dirs {
            block(
                "c",
                Case {
                    direction,
                    rtt,
                    ..Case::new(&silence(SECOND))
                },
                1000,
                0,
            )
        }
    }
    let mut s = clean();
    s.end = 10 * SECOND;
    s.holes[0].start = 4 * SECOND;
    for rtt in [43000, 150000, 300000] {
        block(
            "d",
            Case {
                slow_after: Some(3_500_000),
                rtt,
                ..Case::new(&s)
            },
            1000,
            0,
        );
    }
    for kbps in [256, 1000] {
        for s in [clean(), silence(SECOND)] {
            block("e", Case::new(&s), 1000, kbps);
        }
    }
    for length in [300_000, SECOND, 2 * SECOND] {
        for timer in [200_000, 300_000, 400_000] {
            block(
                "f",
                Case {
                    timer,
                    ..Case::new(&silence(length))
                },
                1000,
                0,
            )
        }
    }
}

#[test]
fn previous_rows() {
    if std::env::var("SEAM_SENDER_MATRIX").as_deref() != Ok("1") {
        return;
    }
    for s in [silence(SECOND), silence(2 * SECOND), silence(3_500_000)] {
        let c = Case::new(&s);
        if s.case == 3500 {
            table_stream(
                Case {
                    route: Route::Switch,
                    ..c
                },
                1000,
                false,
            )
        } else {
            for timer in [0, 300_000] {
                for kib in [64, 128] {
                    table_stream(Case { timer, kib, ..c }, 1000, false)
                }
            }
        }
    }
    for s in parse(DATA).into_iter().filter(|s| s.case != 2) {
        table_stream(
            Case {
                rtt: 0,
                ..Case::new(&s)
            },
            1000,
            false,
        );
    }
}
