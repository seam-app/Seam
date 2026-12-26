//! Virtual TCP send budget and the cost of the resulting backlog at injection.
//! Only ordinary fallback motion is replaceable. An explicit carry or note,
//! a press, or any other reliable write goes straight to the ordered stream.
use super::motion_replay::Tuning;
use super::weak_link_bench::{play, Lane, Packet, Setup};
use seam_net::motion_gate::{MotionGate, VirtualStream};
use seam_proto::Motion;

const FRAME: usize = 40;
const SOCKET: usize = 65_536;
const START: u64 = 500_000;
const POLICIES: [Policy; 5] = [
    Policy::Old,
    Policy::Cap(2048),
    Policy::Cap(4096),
    Policy::Cap(8192),
    Policy::Learned,
];

#[derive(Clone, Copy)]
enum Policy {
    Old,
    Cap(usize),
    Learned,
}

fn admitted(
    policy: Policy,
    gate: &mut MotionGate,
    tail: Option<usize>,
    now: u64,
) -> Option<Motion> {
    match policy {
        Policy::Cap(cap) if tail.is_some_and(|bytes| bytes > cap) => return None,
        Policy::Learned => gate.outstanding(tail, now),
        _ => {}
    }
    gate.next(now)
}

fn total(seq: u64) -> Motion {
    Motion {
        seq,
        epoch: 1,
        cum_dx: seq as f64,
        cum_dy: -(seq as f64),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Stats {
    burst: usize,
    age: u64,
    gap: u64,
    count: usize,
}

// A 50 us clock resolves both legs of the 0.3 ms case. At most one record
// leaves per tick. Both directions stall. A paired ACK waits for the next
// delivery, with a 40 ms timeout when the second record does not follow.
fn trace(policy: Policy, rtt: u64, step: u64, paired: bool, hole: u64) -> Stats {
    let mut gate = MotionGate::default();
    let mut stream = VirtualStream::<Motion>::new(SOCKET);
    let end = START + hole;
    let stop = if hole == 0 { 3_000_000 } else { end };
    stream.hole(START, end);
    stream.ack_hole(START, end);
    stream.ack_delay(rtt / 2);
    let mut last = None;
    let mut stats = Stats::default();
    let mut sent = 0;
    let mut final_seq = 0;
    // Delay observation of the receiver's cumulative ACK until a pair
    // or the timer completes. The socket itself is never the limiting
    // factor on a clean path at these rates.
    let mut pending_ack = None;
    let mut retired = 0;
    let mut acked = 0;
    for now in (0..stop + 1_000_000).step_by(50) {
        while let Some(m) = stream.pop(now) {
            final_seq = m.seq;
            if now == end && hole > 0 {
                stats.burst += 1;
            }
            stats.age = stats.age.max(now - (m.seq - 1) * step);
            if let Some(prev) = last {
                stats.gap = stats.gap.max(now - prev);
            }
            last = Some(now);
            stats.count += 1;
        }
        let used = stream.outstanding(now);
        let arrived = sent - used;
        if !paired || arrived - acked >= 2 * FRAME || pending_ack.is_some_and(|t| now >= t) {
            acked = arrived;
            pending_ack = None;
        } else if arrived > retired {
            pending_ack = Some(now + 40_000);
        }
        retired = arrived;
        if now < stop && now % step == 0 {
            gate.offer(total(now / step + 1), now);
        }
        let outstanding = sent - acked;
        if outstanding + FRAME <= SOCKET {
            if let Some(m) = admitted(policy, &mut gate, Some(outstanding), now) {
                assert!(stream.send(m, FRAME, now + rtt / 2));
                gate.sent(FRAME, now);
                sent += FRAME;
            }
        }
    }
    assert_eq!(final_seq, stop.div_ceil(step));
    stats
}

#[test]
fn compare_stream_budgets() {
    for rtt in [
        300, 3_000, 10_000, 43_000, 64_000, 80_000, 100_000, 200_000, 300_000,
    ] {
        for step in [1_000, 8_000] {
            let rate = 1_000_000 / step;
            for paired in [false, true] {
                let a = POLICIES.map(|p| trace(p, rtt, step, paired, 0));
                let pairs = a
                    .iter()
                    .map(|s| format!("{} {} {}", s.age, s.gap, s.count))
                    .collect::<Vec<_>>()
                    .join(" ");
                println!("cadence {rtt} {rate} {} {pairs}", u8::from(paired));
                assert_eq!(a[0], a[4]);
                assert_eq!(a[0].gap, step);
                assert_eq!(a[0].age, rtt / 2);
            }
            for hole in [100_000, 130_000, 200_000, 1_000_000, 2_000_000] {
                let n = POLICIES.map(|p| trace(p, rtt, step, false, hole).burst);
                println!(
                    "burst {rtt} {rate} {hole} {} {} {} {} {}",
                    n[0], n[1], n[2], n[3], n[4]
                );
                for (count, cap) in n[1..4].iter().zip([2048, 4096, 8192]) {
                    assert!(*count <= cap / FRAME + 1);
                }
            }
        }
    }
}

#[test]
fn unavailable_feedback_releases_the_latest_and_control_bypasses_the_cap() {
    let mut gate = MotionGate::default();
    let mut stream = VirtualStream::new(SOCKET);
    stream.hole(0, 100_000);
    for i in 1..=4 {
        gate.offer(total(i), i);
        assert!(admitted(Policy::Cap(2048), &mut gate, Some(2_080), i).is_none());
        assert!(stream.send(i, 60, i));
    }
    assert_eq!(
        admitted(Policy::Cap(2048), &mut gate, None, 5),
        Some(total(4))
    );
    let labels: Vec<_> = std::iter::from_fn(|| stream.pop(100_000)).collect();
    assert_eq!(labels, [1, 2, 3, 4]);
}

// Keep the hand's final total independent of how many earlier records were
// irrevocably written. Spread the release across two milliseconds. One
// final total, sent as soon as ACKs return, arrives one 3 ms RTT later.
fn cost(hole: u64, count: u64, call_cost_us: u64, press: bool) -> u64 {
    let end = START + hole;
    let packet = |seq, hand_us, arrival_us| Packet {
        lane: Lane::Motion,
        motion: total(seq),
        hand_us,
        arrival_us,
        press: 0,
    };
    let mut packets: Vec<_> = (0..500)
        .map(|i| packet(i + 1, i * 1000, i * 1000))
        .collect();
    let reports = count.max(hole / 1000);
    for i in 0..count {
        packets.push(packet(
            501 + i,
            START + i * hole / reports,
            end + i * 2000 / count,
        ));
    }
    let final_motion = packet(501 + reports, end, end + 3000);
    packets.push(final_motion);
    if press {
        packets.push(Packet {
            lane: Lane::Stream,
            press: 1,
            ..final_motion
        });
    }
    let output = play(
        &packets,
        Setup {
            call_cost_us,
            ..Setup::from(Tuning::default())
        },
    );
    let shown = output.shown.last().unwrap();
    assert_eq!(shown.motion, final_motion.motion);
    if press {
        assert_eq!(output.presses[0].1, shown.shown_us + call_cost_us);
        output.presses[0].1 - end
    } else {
        shown.shown_us - end
    }
}

#[test]
fn after_the_hole() {
    for hole in [1_000_000, 2_000_000] {
        for count in [4, 52, 100, 103, 205, 1000, 1600] {
            for us in [0, 100, 500] {
                let cursor = cost(hole, count, us, false);
                let click = cost(hole, count, us, true);
                println!("tail {hole} {count} {us} {cursor} {click}");
                assert!(cursor >= 3000 + us);
                assert!(click >= 3000 + us * 2);
            }
        }
    }
}
