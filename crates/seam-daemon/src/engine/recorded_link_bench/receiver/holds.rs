//! One logical unit per report, 1 kHz hand. UDP stride 3, TCP stride 1.
//! Time in us. No wall clock, real network, display or input.
use super::super::super::motion_skip::{Recovery, Room};
use super::*;
use seam_proto::HostId;
use std::time::Instant;

fn run(seq: u64, arrival_us: u64) -> Packet {
    Packet {
        hand_us: seq * 1000,
        arrival_us,
        lane: Lane::Motion,
        press: 0,
        motion: Motion {
            seq,
            epoch: 1,
            cum_dx: seq as f64,
            cum_dy: 0.,
        },
    }
}
fn enabled() -> bool {
    std::env::var("SEAM_RECEIVER_ROWS").as_deref() == Ok("1")
}
pub(super) fn pair(id: &str, p: &[Packet], cost: u64, h: Hand, end: u64) -> usize {
    let a = replay(p, cost, false);
    let b = replay(p, cost, true);
    let travel = p.last().unwrap().motion.cum_dx as u64;
    verify(&a, &b, travel);
    if b.skips == 0 {
        assert!(a == b, "{id} differs without skip");
    }
    // Ordered checkpoints also carry motion. A stale duplicate has the same capture.
    let mut times = vec![0; p.last().unwrap().motion.seq as usize + 1];
    for packet in p {
        times[packet.motion.seq as usize] = packet.hand_us
    }
    let (x, y, lo, hi) = metrics(&a, &b, h, end, &times);
    let finish = |d: &Playback| d.shown.last().unwrap().shown_us;
    assert!(y[2] <= travel);
    // Exact end-to-end completion gain also covers a hand stopping in the hole.
    println!(
        "PAIR {id} {cost} {} {} {} {} {} {lo} {hi} {} {} {} {} {} {} {travel} {}",
        h.variant,
        b.skips,
        b.skipped,
        x[0],
        y[0],
        x[1],
        y[1],
        x[2],
        y[2],
        finish(&a),
        finish(&b),
        u8::from(y[2] > x[2])
    );
    b.skips
}

fn single(stride: u64, ms: u64, span: u64, tail: u64, v: u64) -> Vec<Packet> {
    let start = 300;
    let release = (start + ms) * 1000;
    let shift = v * 1000 / VARIANTS;
    let mut last = 0;
    (stride..=start + ms + tail)
        .step_by(stride as usize)
        .map(|i| {
            let mut t = i * 1000 + shift;
            if i > start && i <= start + ms {
                t = release + shift + (i - start) * span / ms
            }
            last = last.max(t);
            Packet {
                hand_us: i * 1000 + shift,
                ..run(i, last)
            }
        })
        .collect()
}

#[test]
fn controls() {
    if !enabled() {
        return;
    }
    for v in 0..VARIANTS {
        for (stride, ms, cost) in [(3, 300, 2500), (1, 2000, 500)] {
            for ka in 0..=if stride == 3 { 2 } else { 0 } {
                let mut p = single(stride, ms, 2205, 0, v);
                if ka != 0 {
                    let i = if ka == 1 { 100 } else { 150 };
                    let t = p[i].arrival_us - 1;
                    p.insert(
                        i,
                        Packet {
                            lane: Lane::Keepalive,
                            hand_us: 400000,
                            ..run(0, t)
                        },
                    );
                }
                let n = pair(
                    &format!("control-{ms}-{ka}"),
                    &p,
                    cost,
                    Hand::new(1000, false, v),
                    (300 + ms) * 1000,
                );
                if ka == 0 {
                    assert_eq!(n, 1)
                }
            }
        }
    }
}

fn room() -> Room {
    Room {
        x: 5000.,
        y: 5000.,
        width: 10000.,
        height: 10000.,
    }
}
fn decision(costs: &[(u64, u64)], n: u64) -> usize {
    let host = HostId::from_u128(7);
    let start = Instant::now();
    let at = |us| start + Duration::from_micros(us);
    let mut r = Recovery::new(Duration::from_millis(200));
    for &(time, cost) in costs {
        r.calls.record(at(time), Duration::from_micros(cost))
    }
    let m = |i| run(i, 0).motion;
    r.arrival(host, m(1), at(6000000));
    for i in 2..=301 {
        r.arrival(host, m(i), at(6300000))
    }
    let now = at(6303000);
    assert!(r.queue_due(now));
    r.stretch(
        now,
        m(301 - n),
        room(),
        (302 - n..=301).map(|i| Some(m(i))),
        std::iter::empty(),
    )
}
#[test]
fn waiting_work() {
    for n in [190, 199, 200, 201, 210] {
        let count = decision(&[(6000000, 1000); 9], n);
        println!("WORK {n} {count}");
        assert_eq!(count, if n > 200 { n as usize } else { 0 })
    }
}

const COSTS: [u64; 6] = [0, 50, 200, 500, 1000, 2500];
#[test]
fn sustained() {
    if !enabled() {
        return;
    }
    for v in 0..VARIANTS {
        for ms in [300, 1000, 1500, 2000] {
            for stride in [1, 3] {
                for tail in [0, 2100] {
                    let p = single(stride, ms, 2205, tail, v);
                    for cost in COSTS {
                        let h = Hand::new(1000, false, v);
                        let end = (300 + ms + tail) * 1000;
                        pair(&format!("held-{stride}-{ms}-{tail}"), &p, cost, h, end);
                        if stride == 3 && tail > 0 {
                            let lost: Vec<_> = p
                                .iter()
                                .copied()
                                .filter(|x| x.motion.seq <= 300 || x.motion.seq > 300 + ms)
                                .collect();
                            assert_eq!(pair(&format!("lost-{ms}"), &lost, cost, h, end), 0);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn trains() {
    if !enabled() {
        return;
    }
    for v in 0..VARIANTS {
        for (count, ms) in [(5, 210), (10, 400)] {
            for gap in [50, 100, 200, 500] {
                let end = 300u64 + count * (ms + gap);
                for stride in [1, 3] {
                    let mut last = 0;
                    let p: Vec<_> = (stride..=end)
                        .step_by(stride as usize)
                        .map(|i| {
                            let offset = i.saturating_sub(301) % (ms + gap);
                            let t = if i > 300 && offset < ms {
                                (i - offset - 1 + ms) * 1000 + (offset + 1) * 2205 / ms
                            } else {
                                i * 1000
                            };
                            last = last.max(t);
                            run(i, last + v * 1000 / VARIANTS)
                        })
                        .collect();
                    for cost in [0, 200, 1000, 2500] {
                        let n = pair(
                            &format!("train-{stride}-{count}-{ms}-{gap}"),
                            &p,
                            cost,
                            Hand::new(1000, false, v),
                            end * 1000,
                        );
                        assert!(n <= count as usize);
                    }
                }
            }
        }
    }
}

#[test]
fn estimates() {
    // Direct Recovery experiment, not play. 250 pending 1 kHz reports
    // after 50 have already drained. No new arrivals. Serial FIFO service
    // begins at the decision, so finish gain is 249 real calls on a skip.
    for (label, old, actual, fresh, age, expected) in [
        ("quarter", 250, 1000, 0, 0, false),
        ("fourfold", 1000, 250, 0, 0, true),
        ("four", 1000, 1000, 0, 1, false),
        ("expired", 1000, 1000, 0, 5100000, false),
        ("single", 50, 50000, 1, 0, false),
        ("five", 50, 50000, 5, 0, true),
        ("rise4", 50, 1000, 4, 0, false),
        ("rise5", 50, 1000, 5, 0, true),
        ("fall4", 1000, 50, 4, 0, true),
        ("fall5", 1000, 50, 5, 0, false),
    ] {
        let count = if label == "four" { 4 } else { 9 };
        let mut time = 6303000 - age;
        let mut samples = vec![];
        for i in 0..count {
            let cost = if i < fresh { actual } else { old };
            samples.push((time, cost));
            time -= cost;
        }
        samples.reverse();
        let n = decision(&samples, 250);
        assert_eq!(n, if expected { 250 } else { 0 });
        let service = if label == "single" || label == "five" {
            50
        } else {
            actual
        };
        println!(
            "EST {label} {n} {} {}",
            250 * service,
            if n > 0 { service } else { 250 * service }
        );
    }
}

#[test]
fn ordered() {
    if !enabled() {
        return;
    }
    for v in 0..VARIANTS {
        for cost in [200, 500] {
            for (kind, edges) in [
                ("click", &[1300, 1301][..]),
                ("drag", &[800, 1800]),
                ("key", &[200, 2250]),
                ("wheel", &[1300]),
                ("cross", &[]),
            ] {
                let mut p = single(1, 2000, 2205, 0, v);
                for (i, &seq) in edges.iter().enumerate() {
                    let event = &mut p[seq - 1];
                    event.lane = Lane::Stream;
                    event.press = (i + 1) as u32;
                }
                if kind == "cross" {
                    for x in &mut p[1300..] {
                        x.motion.epoch = 2;
                    }
                    let stale = Packet {
                        arrival_us: p[1700].arrival_us,
                        ..p[1299]
                    };
                    p.insert(1701, stale);
                }
                let b = replay(&p, cost, true);
                assert_eq!(b.presses.len(), edges.len());
                assert!(b.skips <= edges.len() + 1);
                for (i, &seq) in edges.iter().enumerate() {
                    let (id, t) = b.presses[i];
                    assert_eq!(id, i as u32 + 1);
                    let j = b.shown.partition_point(|s| s.shown_us <= t);
                    assert_eq!(
                        b.shown[j - 1].motion,
                        p[seq - 1].motion,
                        "{kind} {v} {cost}"
                    );
                    assert_eq!(b.shown[j - 1].shown_us + cost, t);
                }
                if edges.len() == 2 {
                    let held = b
                        .shown
                        .iter()
                        .filter(|s| (edges[0]..=edges[1]).contains(&(s.motion.seq as usize)))
                        .count();
                    assert_eq!(held, edges[1] - edges[0] + 1, "{kind} {cost} {v}");
                }
                if kind == "cross" {
                    let j = b.shown.iter().position(|s| s.motion.epoch == 2).unwrap();
                    assert_eq!(b.shown[j].motion.seq, 1301);
                    assert!(b.shown[j..].iter().all(|s| s.motion.epoch == 2));
                }
                pair(kind, &p, cost, Hand::new(1000, false, v), 2300000);
            }
        }
    }
}

#[test]
fn borders() {
    use super::super::super::motion_skip::prefix;
    let base = run(1, 0).motion;
    for (xs, n) in [
        ([100., 20.], 2),
        ([5100., 20.], 0),
        ([100., 5100.], 0),
        ([5001., 5001.], 0),
    ] {
        let path = xs.into_iter().enumerate().map(|(i, x)| {
            Some(Motion {
                cum_dx: x,
                cum_dy: i as f64,
                ..run(i as u64 + 2, 0).motion
            })
        });
        assert_eq!(prefix(base, room(), false, path), n);
    }
}

#[test]
fn release_span() {
    if !enabled() {
        return;
    }
    for v in 0..VARIANTS {
        for stride in [1, 3] {
            for span in [2205, 20000, 100000, 500000] {
                let p = single(stride, 2000, span, 0, v);
                for cost in COSTS {
                    pair(
                        &format!("span-{stride}-{span}"),
                        &p,
                        cost,
                        Hand::new(1000, false, v),
                        2300000,
                    );
                }
            }
        }
    }
}
