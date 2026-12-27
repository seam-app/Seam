//! R1-R3, single wide virtual display, normal speed, no ordered events.
//! Compare every completion (sequence, cumulative position, local time)
//! before computing differences. Time and age in us, steps in milliunits.
//! Each CHECK is one phase, not an aggregate. The 1 ms grid excludes rests.
//! A missing input is not a skipped point. Compare against the ungated
//! completion list, which already accounts for coalescing at the sender.
use super::super::weak_link_bench::{Playback, Setup};
use super::*;
use std::time::Duration;

fn replay(p: &[Packet], cost: u64, on: bool) -> Playback {
    let t = Tuning {
        skip_after: on.then_some(Duration::from_millis(200)),
        ..Default::default()
    };
    play(
        p,
        Setup {
            call_cost_us: cost,
            ..Setup::from(t)
        },
    )
}

fn verify(a: &Playback, b: &Playback, travel: u64) {
    for d in [a, b] {
        assert_eq!(d.shown.last().unwrap().motion.cum_dx, travel as f64);
        assert!(d
            .shown
            .windows(2)
            .all(|w| w[0].motion.seq < w[1].motion.seq && w[0].shown_us <= w[1].shown_us));
    }
    let (mut jumps, mut omitted, mut i) = (0, 0, 0);
    for out in &b.shown {
        let prev = i;
        while a.shown[i].motion.seq < out.motion.seq {
            i += 1
        }
        assert_eq!(a.shown[i].motion, out.motion);
        jumps += usize::from(prev != i);
        omitted += i - prev;
        i += 1
    }
    assert_eq!((jumps, omitted), (b.skips, b.skipped));
}

// Peak age, frozen frames, maximum step. Also capture the largest
// transient improvement and regression, even if peak age is unchanged.
fn metrics(
    a: &Playback,
    b: &Playback,
    h: Hand,
    end: u64,
    times: &[u64],
) -> ([u64; 3], [u64; 3], i64, i64) {
    let mut pos = [0; 2];
    let mut result = [[0; 3]; 2];
    let (mut low, mut high) = (0, 0);
    let ds = [&a.shown, &b.shown];
    for t in (0..end).step_by(1000) {
        let Some(start) = h.moving(t) else { continue };
        let mut age = [0; 2];
        for k in 0..2 {
            let p = &mut pos[k];
            while *p < ds[k].len() && ds[k][*p].shown_us <= t {
                *p += 1
            }
            let cap = if *p == 0 {
                0
            } else {
                times[ds[k][*p - 1].motion.seq as usize]
            };
            age[k] = t - start.max(cap);
            result[k][0] = result[k][0].max(age[k])
        }
        let delta = age[1] as i64 - age[0] as i64;
        low = low.min(delta);
        high = high.max(delta)
    }
    for (k, shown) in ds.into_iter().enumerate() {
        let (mut last, mut i, mut prev) = (0, 0, 0);
        for frame in 0.. {
            let t = h.frame + frame * SECOND / 60;
            while i < shown.len() && shown[i].shown_us <= t {
                i += 1
            }
            let travel = if i == 0 {
                0
            } else {
                shown[i - 1].motion.cum_dx as u64
            };
            result[k][2] = result[k][2].max(travel - last);
            if frame != 0
                && t < end
                && travel == last
                && h.moving(t).is_some_and(|start| start <= prev)
            {
                result[k][1] += 1
            }
            last = travel;
            prev = t;
            if t >= end && i == shown.len() {
                break;
            }
        }
    }
    (result[0], result[1], low, high)
}

fn compare(group: &str, s: &Schedule, rate: u64, rests: bool, pause: u64, cost: u64) {
    for v in 0..VARIANTS {
        let mut h = Hand::new(rate, rests, v);
        if pause > 0 {
            h.pause = Some((SECOND, SECOND + pause))
        }
        let (p, travel) = packets(s, h);
        let a = replay(&p, cost, false);
        let b = replay(&p, cost, true);
        assert!(
            a == b,
            "{group} {} {rate} {rests} {pause} {cost} {v} skips {}",
            s.case,
            b.skips
        );
        verify(&a, &b, travel);
        let (before, after, low, high) = metrics(&a, &b, h, s.end, &capture_times(&p));
        let diff = usize::from(a != b);
        println!("CHECK {group} {} {rate} {} {pause} {cost} {v} {diff} {} {} {} {} {low} {high} {} {} {} {}",s.case,u8::from(rests),b.skips,b.skipped,before[0],after[0],before[1],after[1],before[2],after[2]);
    }
}

// The measured median hole's 2205 us release span, linearly interpolated.
// Quiet keepalives still traverse the ordinary UDP sender during the pause.
fn short(ms: u64, pause: u64) -> Schedule {
    let mut s = constant(ms * 1000);
    s.end += pause;
    s.delays = parse(DATA).pop().unwrap().delays;
    if let Some(g) = s.holes.first_mut() {
        g.start += pause;
        g.span = 2205
    }
    s
}

#[test]
fn first_reading() {
    if std::env::var("SEAM_RECEIVER_ROWS").as_deref() != Ok("1") {
        println!("skipped: set SEAM_RECEIVER_ROWS=1");
        return;
    }
    for pause in [150_000, 250_000, SECOND] {
        for ms in [5, 10, 20, 50, 113] {
            for rate in [125, 1000] {
                for cost in [0, 200, 1000, 2500] {
                    compare("rest", &short(ms, pause), rate, false, pause, cost)
                }
            }
        }
    }
    for cost in [0, 200, 1000] {
        for s in parse(DATA).into_iter().filter(|s| s.case == 2) {
            for rate in [125, 250, 500, 1000] {
                for rests in [false, true] {
                    compare("R2", &s, rate, rests, 0, cost)
                }
            }
        }
        for ms in [0, 150, 190, 199] {
            for rate in [125, 250, 500, 1000] {
                compare(
                    if ms < 200 { "below" } else { "edge" },
                    &short(ms, 0),
                    rate,
                    false,
                    0,
                    cost,
                )
            }
        }
        for mut s in parse(DATA).into_iter().filter(|s| s.case != 2) {
            for kind in ["R1F", "R1H"] {
                for rate in [125, 250, 500, 1000] {
                    for rests in [false, true] {
                        compare(kind, &s, rate, rests, 0, cost)
                    }
                }
                for g in &mut s.holes {
                    g.length /= 2
                }
            }
        }
        if let Some(data) = full_data() {
            for s in parse(&data) {
                for rests in [false, true] {
                    compare("full", &s, 1000, rests, 0, cost)
                }
            }
        }
    }
}
fn proof(enabled: bool) {
    let p: Vec<_> = (1..=110)
        .map(|i| Packet {
            lane: Lane::Motion,
            press: 0,
            hand_us: i * 3000,
            arrival_us: if i <= 10 { i * 3000 } else { 333_000 },
            motion: Motion {
                seq: i * 3,
                epoch: 1,
                cum_dx: i as f64,
                cum_dy: 0.,
            },
        })
        .collect();
    let b = replay(&p, 2500, enabled);
    // 100 packets covering 300 reports, 250 ms total service.
    assert_eq!(b.skips, 1, "missing jump");
    assert!(b.skipped >= 80);
    verify(&replay(&p, 2500, false), &b, 110);
}

#[test]
fn hundred_waiting_packets() {
    proof(true)
}
#[test]
#[should_panic(expected = "missing jump")]
fn disabled_bound_breaks_proof() {
    proof(false)
}

mod starts;

mod holds;
