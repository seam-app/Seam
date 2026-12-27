//! Input fixtures only. Do not evaluate a new policy until its commit arrives.
//! Use exact (epoch, seq, completion us) when comparing these fixtures.
//! The 1 ms display grid cannot distinguish all 2/4/8 kHz reports.
//! Cross requires epoch-aware playback: the current shared play function
//! assumes globally increasing sequences, even across a change of epoch.

use super::*;

#[derive(Clone, Copy, Debug, PartialEq)]
enum History {
    Slow,
    Sixty,
    Uneven,
    New,
    Cross,
    Known,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Link {
    Udp,
    Missing,
    Late,
    Tcp,
    TcpWithKa,
}
#[derive(Clone, Copy, Debug, PartialEq)]
enum Group {
    Gate,
    Fast,
    HeldControl,
}

#[derive(Clone, Copy, Debug)]
struct Start {
    group: Group,
    history: History,
    link: Link,
    hz: u64,
    pause: u64,
    hold: u64,
}

fn cases(mut visit: impl FnMut(Start)) {
    for hz in [125, 1000, 2000, 4000, 8000] {
        let group = if hz > 1000 { Group::Fast } else { Group::Gate };
        for hold in [20_000, 50_000, 113_000, 126_000] {
            let base = Start {
                group,
                hz,
                hold,
                pause: 250_000,
                history: History::Slow,
                link: Link::Udp,
            };
            for history in [
                History::Slow,
                History::New,
                History::Known,
                History::Cross,
                History::Sixty,
                History::Uneven,
            ] {
                if group == Group::Fast
                    && !matches!(history, History::Slow | History::New | History::Known)
                {
                    continue;
                }
                visit(Start { history, ..base });
            }
            if group == Group::Gate {
                for link in [Link::Missing, Link::Late, Link::Tcp] {
                    visit(Start { link, ..base })
                }
                if hold == 113_000 {
                    for pause in [100_000, 150_000, 200_000] {
                        visit(Start {
                            pause,
                            history: History::Known,
                            ..base
                        })
                    }
                }
            }
        }
        if group == Group::Fast {
            for hold in [300_000, SECOND] {
                visit(Start {
                    group: Group::HeldControl,
                    hz,
                    hold,
                    pause: 0,
                    history: History::Known,
                    link: Link::Udp,
                })
            }
        }
    }
}

const START: u64 = 5 * SECOND;
fn motion(epoch: u64, seq: u64, travel: u64, hand_us: u64, arrival_us: u64) -> Packet {
    Packet {
        motion: Motion {
            epoch,
            seq,
            cum_dx: travel as f64,
            cum_dy: 0.,
        },
        hand_us,
        arrival_us,
        lane: Lane::Motion,
        press: 0,
    }
}

// Timing-only TCP input is unpaced and ordered, without UDP feedback.
// For UDP a change of source starts a fresh pacing estimate. The uninterrupted
// held controls instead use one continuous sender. In every case a held
// segment drains in order over the measured 2205 us span.
fn fixture(c: Start, phase: u64) -> Vec<Packet> {
    let h = Hand::new(c.hz, false, phase);
    let end = START + c.hold + 250_000;
    let s = Schedule {
        case: c.hold,
        end,
        step: 20_000,
        delays: vec![1500],
        holes: vec![Hole {
            start: START,
            length: c.hold,
            span: 2205,
        }],
    };
    if c.group == Group::HeldControl {
        return packets(&s, h).0;
    }
    let mut out = vec![];
    let mut seq = 0;
    let mut travel = 0;
    let stop = START - c.pause;
    if c.history != History::New {
        let warm = Hand::new(
            match c.history {
                History::Sixty => 60,
                History::Known => c.hz,
                _ => 125,
            },
            false,
            phase,
        );
        if c.history == History::Uneven {
            let mut t = warm.phase;
            while t < stop {
                let dt = [6000, 11000, 7000, 16000][seq as usize % 4];
                seq += 1;
                travel += dt;
                out.push(motion(1, seq, travel, t, t + 1500));
                t += dt;
            }
        } else {
            send(stop, warm, |sent, p| {
                if let Some(p) = p {
                    seq = p.seq;
                    travel = p.travel;
                    out.push(motion(1, seq, travel, p.capture, sent + 1500));
                }
            });
        }
    }
    if c.link != Link::Tcp {
        let mut t = stop + 100_000;
        while t < START {
            if !(t == stop + 100_000 && c.link == Link::Missing) {
                let delay = if t == stop + 100_000 && c.link == Link::Late {
                    126_000
                } else {
                    1500
                };
                out.push(Packet {
                    lane: Lane::Keepalive,
                    ..motion(1, 0, 0, t, t + delay)
                });
            }
            t += 100_000;
        }
    }
    let epoch = if c.history == History::Cross {
        seq = 0;
        travel = 0;
        2
    } else {
        1
    };
    let mut arrival = arrivals(&s, phase);
    if matches!(c.link, Link::Tcp | Link::TcpWithKa) {
        for t in (START + h.phase..end).step_by(h.interval as usize) {
            seq += 1;
            travel += h.interval;
            out.push(motion(epoch, seq, travel, t, arrival(t)));
        }
    } else {
        send(end - START, h, |sent, p| {
            if let Some(p) = p {
                out.push(motion(
                    epoch,
                    seq + p.seq,
                    travel + p.travel,
                    START + p.capture,
                    arrival(START + sent),
                ));
            }
        });
    }
    out.sort_by_key(|p| p.arrival_us);
    out
}

#[test]
fn validate_inputs_without_running_the_bound() {
    let mut totals = [0; 3];
    cases(|c| {
        totals[c.group as usize] += 1;
        for phase in [0, 15] {
            let p = fixture(c, phase);
            let mut prior = None::<Motion>;
            let mut resumed = false;
            let mut last = 0;
            for packet in p.iter().filter(|p| p.lane == Lane::Motion) {
                let m = packet.motion;
                assert!(packet.arrival_us >= packet.hand_us && m.seq > 0);
                if packet.hand_us >= START && !resumed {
                    assert!(packet.arrival_us >= START + c.hold);
                    if c.group != Group::HeldControl {
                        assert_eq!(
                            m.seq,
                            if matches!(c.history, History::Cross | History::New) {
                                1
                            } else {
                                last + 1
                            }
                        );
                    }
                    resumed = true;
                }
                if let Some(prev) = prior {
                    assert!(m.epoch > prev.epoch || m.seq > prev.seq);
                }
                prior = Some(m);
                last = m.seq;
            }
            assert!(resumed);
            if c.link == Link::Tcp {
                assert!(p.iter().all(|p| p.lane == Lane::Motion))
            }
        }
    });
    assert_eq!(totals, [78, 36, 6]);
}

#[test]
fn gate_starts() {
    if std::env::var("SEAM_RECEIVER_ROWS").as_deref() != Ok("1") {
        return;
    }
    cases(|c| {
        if c.group != Group::Gate {
            return;
        }
        for v in 0..VARIANTS {
            let p = fixture(c, v);
            for cost in [0, 200, 1000, 2500] {
                let a = replay(&p, cost, false);
                let b = replay(&p, cost, true);
                assert!(a == b, "{c:?} {v} {cost} skips {}", b.skips);
                assert_eq!(a.shown.last().unwrap().motion, p.last().unwrap().motion);
                assert!(a.shown.windows(2).all(|w| {
                    let x = w[0].motion;
                    let y = w[1].motion;
                    (x.epoch, x.seq) < (y.epoch, y.seq)
                }));
                println!("START {cost} {v} {c:?}");
            }
        }
    })
}

#[test]
fn fast() {
    if std::env::var("SEAM_RECEIVER_ROWS").as_deref() != Ok("1") {
        return;
    }
    cases(|c| {
        if c.group == Group::Gate {
            return;
        }
        for v in 0..VARIANTS {
            for link in [Link::Udp, Link::Tcp, Link::TcpWithKa] {
                if c.group == Group::HeldControl && link != Link::Udp {
                    continue;
                }
                let p = fixture(Start { link, ..c }, v);
                let mut h = Hand::new(c.hz, false, v);
                if c.pause > 0 {
                    h.pause = Some((
                        if c.history == History::New {
                            0
                        } else {
                            START - c.pause
                        },
                        START,
                    ))
                }
                let id = format!("{link:?}-{}-{:?}-{}", c.hz, c.history, c.hold);
                super::holds::pair(&id, &p, 2500, h, START + c.hold + 250000);
            }
        }
    })
}

#[test]
fn proof_window() {
    use super::super::super::motion_skip::Recovery;
    use seam_proto::HostId;
    use std::time::Instant;
    if std::env::var("SEAM_RECEIVER_ROWS").as_deref() != Ok("1") {
        return;
    }
    for (hz, hold) in [1000, 2000, 4000, 8000]
        .map(|hz| (hz, 0))
        .into_iter()
        .chain([100, 126, 140, 150, 160, 180, 199].map(|ms| (1000, ms * 1000)))
        .chain([(4000, 20000)])
    {
        for link in [Link::Tcp, Link::TcpWithKa] {
            for v in 0..VARIANTS {
                let c = Start {
                    group: Group::Gate,
                    history: History::Slow,
                    link,
                    hz,
                    pause: 250000,
                    hold,
                };
                let p = fixture(c, v);
                let mut h = Hand::new(hz, false, v);
                h.pause = Some((START - c.pause, START));
                let count = super::holds::pair(
                    &format!("{link:?}-{hz}-{hold}"),
                    &p,
                    2500,
                    h,
                    START + hold + 250000,
                );
                let mut r = Recovery::new(Duration::from_millis(200));
                let host = HostId::from_u128(7);
                let start = Instant::now();
                let (mut held, mut ordinary) = (0, 0);
                for x in &p {
                    let at = start + Duration::from_micros(x.arrival_us);
                    if x.lane == Lane::Keepalive {
                        r.keepalive(host, at);
                        continue;
                    }
                    r.arrival(host, x.motion, at);
                    if x.hand_us >= START {
                        if x.hand_us < START + hold {
                            held += 1
                        } else {
                            ordinary += 1
                        }
                        if r.queue_due(at) {
                            break;
                        }
                    }
                }
                if count > 0 {
                    println!("PROOF {link:?} {hz} {hold} {v} {held} {ordinary}");
                    assert_eq!(held + ordinary, 200);
                }
            }
        }
    }
}
