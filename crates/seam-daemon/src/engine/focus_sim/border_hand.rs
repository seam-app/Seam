//! A hand at the borders of three computers in a row, at 790 reports a second, in virtual time:
//! how often does the cursor change computers, and how long does it stay?
//!
//! Written for a fault in which the cursor comes home to the middle computer many times within
//! seconds, some of the stays only milliseconds long, with returns from both neighbours. No
//! corner joins three screens here: the two outer computers are 3,640 units apart.
//!
//! ```text
//!   A 1920x1080 | B1 2560x1440 | B2 1080x1920 | C 1080x1920
//!   (Windows)   | (macOS, main)| (macOS)      | (Windows)
//! ```
//!
//! A covers B1's left edge from y 180 to 1260,
//! C covers B2's right edge from y 20 down.
//!
//! Simulated, and on an ideal system: the mock parks no cursor, a warp leaves no trace in later
//! reports and every report is located where the cursor is. What a real macOS or Windows adds
//! around a park is the subject of `tests/crossing_bench.rs`, in real time. Links deliver in
//! order after a fixed delay; nothing is lost.

use super::*;

// beta.2 already sends the echo and uses the same injected-edge guard as beta.4.
// Its different local-report and park rules are idle on both outer computers:
// neither has a hand. Setup::old would instead simulate 0.8.5.

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const A1: u32 = 1;
const B1: u32 = 2;
const B2: u32 = 12;
const C1: u32 = 3;

fn monitors(host: usize) -> Vec<DisplayInfo> {
    let display = |id: u32, local_x, local_y, width, height, scale, primary| DisplayInfo {
        id,
        name: format!("Display {id}"),
        local_x,
        local_y,
        width,
        height,
        scale,
        primary,
    };
    match host {
        A => vec![display(A1, 0, 0, 1920, 1080, 1.0, true)],
        B => vec![
            display(B1, 0, 0, 2560, 1440, 2.0, true),
            display(B2, 2560, -260, 1080, 1920, 1.0, false),
        ],
        _ => vec![display(C1, 0, 0, 1080, 1920, 1.0, true)],
    }
}

fn canvas(ids: &[HostId]) -> Vec<seam_proto::Placement> {
    let at = |host: usize, display_id, gx, gy, w, h| seam_proto::Placement {
        host: ids[host],
        display_id,
        gx,
        gy,
        w,
        h,
    };
    vec![
        at(A, A1, 0, 0, 1920, 1080),
        at(B, B1, 1920, -180, 2560, 1440),
        at(B, B2, 4480, -440, 1080, 1920),
        at(C, C1, 5560, -420, 1080, 1920),
    ]
}

enum Parcel {
    Message(Box<Message>),
    Motion(seam_proto::Motion),
}

/// What is under way between the computers, and when it arrives.
struct Wire {
    udp_ms: u64,
    tcp_ms: u64,
    under_way: Vec<(u64, usize, usize, Parcel)>,
}

impl Wire {
    /// Every queue is emptied: what a computer sends starts its way, and what is due arrives.
    fn pump(&mut self, sim: &mut Sim) {
        for turn in 0.. {
            let now = sim.clock.load(Ordering::Relaxed);
            let mut any = false;
            for i in 0..3 {
                while sim.job(i) {
                    any = true;
                }
                while sim.control(i) {
                    any = true;
                }
            }
            for (from, row) in sim.links.iter_mut().enumerate() {
                for (to, link) in row.iter_mut().enumerate() {
                    let Some(link) = link.as_mut().filter(|l| l.alive) else {
                        continue;
                    };
                    while let Some(message) = link.far.next_message() {
                        self.under_way
                            .push((now + self.tcp_ms, from, to, Parcel::Message(Box::new(message))));
                    }
                    if let Some(motion) = link.far.next_motion() {
                        self.under_way
                            .push((now + self.udp_ms, from, to, Parcel::Motion(motion)));
                    }
                }
            }
            let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.under_way)
                .into_iter()
                .partition(|parcel| parcel.0 <= now);
            self.under_way = later;
            for (_, from, to, parcel) in due {
                any = true;
                let from = sim.nodes[from].id;
                let node = &mut sim.nodes[to];
                match parcel {
                    Parcel::Message(message) if seam_net::is_input_message(&message) => {
                        enqueue_inject(
                            &node.shared().inject_tx,
                            InjectJob::Message {
                                from,
                                receipt: None,
                                message: *message,
                            },
                        );
                    }
                    Parcel::Message(message) => node.control.push_back(NetEvent::Message {
                        from,
                        message: *message,
                    }),
                    Parcel::Motion(motion) => {
                        enqueue_inject(
                            &node.shared().inject_tx,
                            InjectJob::Motion {
                                from,
                                receipt: None,
                                motion,
                                at: Instant::now(),
                            },
                        );
                    }
                }
            }
            if !any {
                return;
            }
            assert!(
                turn < 5_000,
                "the computers never stop answering each other\n{}",
                sim.report()
            );
        }
    }
}

struct Run {
    sim: Sim,
    wire: Wire,
}

impl Run {
    /// The three computers in the arrangement of this file, the cursor on the middle one.
    fn new(udp_ms: u64, tcp_ms: u64) -> Self {
        let mut sim = Sim::new(NEW);
        let ids: Vec<HostId> = sim.nodes.iter().map(|n| n.id).collect();

        for at in 0..3 {
            let displays = monitors(at);
            sim.nodes[at].mock.set_displays(displays.clone());
            sim.nodes[at].displays = displays;
            handle_displays_changed(&sim.nodes[at].engine.shared);
            for node in &sim.nodes {
                let mut state = node.shared().state.lock().unwrap();
                if let Some(peer) = state.peers.get_mut(&ids[at]) {
                    peer.host.displays.clone_from(&sim.nodes[at].displays);
                }
            }
        }
        sim.place_on(&canvas(&ids));
        sim.quiet();
        sim.heartbeats();
        assert!(sim.disagreement().is_none(), "the start: {}", sim.report());
        Self {
            sim,
            wire: Wire {
                udp_ms,
                tcp_ms,
                under_way: Vec::new(),
            },
        }
    }

    /// Time passes, a millisecond at a time, with a heartbeat every second as in the product.
    fn pass(&mut self, ms: u64) {
        for _ in 0..ms {
            let now = self.sim.clock.fetch_add(1, Ordering::Relaxed) + 1;
            if now.is_multiple_of(1_000) {
                for i in 0..3 {
                    self.sim.run(Op::Heartbeat(i));
                }
            }
            self.wire.pump(&mut self.sim);
        }
    }

    /// Where the middle computer says the cursor is.
    fn cursor_host(&self) -> usize {
        self.sim.index(self.sim.nodes[B].focus().host)
    }

    /// The cursor is brought to the middle computer with its jump key and put at a place there,
    /// long enough before the gesture that nothing of the way there still counts.
    fn home(&mut self, display: u32, x: f64, y: f64) {
        self.sim.hotkey(B, hid::KEY_2);
        self.pass(1_000);
        assert_eq!(self.cursor_host(), B, "the jump home: {}", self.sim.report());
        assert!(
            !self.sim.nodes[B].mock.is_grabbed(),
            "the middle computer has its cursor: {}",
            self.sim.report()
        );
        self.sim.nodes[B].mock.set_cursor_pos(display, x, y);
        // The session learns the place from a report. Along the border, so that nothing leaves.
        for dy in [1.0, -1.0] {
            self.sim.nodes[B].mock.ideal_hand(0.0, dy);
        }
        self.pass(200);
        assert_eq!(self.cursor_host(), B, "the start of a gesture: {}", self.sim.report());
    }

    fn hand(&mut self, dx: f64) {
        self.sim.nodes[B].mock.ideal_hand(dx, 0.0);
        self.wire.pump(&mut self.sim);
    }

    // Seam shares the edge pixel across computers. Local displays use OS distances.
    fn visible_x(&self) -> Option<f64> {
        let node = &self.sim.nodes[self.cursor_host()];
        if node.mock.is_grabbed() {
            return None; // Between release and grant.
        }
        let (display, x, _) = node.mock.cursor_pos();
        Some(
            x + match display {
                A1 => -1919.0,
                B1 => 0.0,
                B2 => 2560.0,
                C1 => 3639.0,
                _ => unreachable!(),
            },
        )
    }

    fn start_on_left(&mut self) {
        self.home(B1, 100.0, 720.0);
        for _ in 0..25 {
            self.hand(-20.0);
            self.pass(2);
        }
        self.pass(300);
        assert_eq!(self.cursor_host(), A);
        assert_eq!(self.visible_x(), Some(-400.0));
    }

    /// Reference is fed before the wire. A position inside the recent path can be late.
    /// Outside it the cursor is wrong even allowing the whole round trip and playout.
    fn stroke(&mut self, reports: &[f64]) -> (f64, u64) {
        let mut reference = vec![self.visible_x().unwrap()];
        let mut worst: f64 = 0.0;
        let mut wrong = 0;
        let mut longest = 0;
        let mut n = 0;
        let mut returned = None;
        let mut previous = self.cursor_host();
        for ms in 1..=reports.len() * 1000 / 790 + 600 {
            let mut x = *reference.last().unwrap();
            if n < reports.len() && ms * 790 / 1000 > n {
                x = (x + reports[n]).clamp(-1919.0, 4718.0);
                self.hand(reports[n]);
                n += 1;
            }
            reference.push(x);
            self.pass(1);
            let host = self.cursor_host();
            if previous != B && host != previous {
                returned = Some(ms);
            }
            if host != B && host != previous {
                if let Some(at) = returned.take() {
                    println!("left again after {} ms", ms - at);
                }
            }
            previous = host;
            if let Some(actual) = self.visible_x() {
                let lag = (self.wire.udp_ms + self.wire.tcp_ms * 2) as usize;
                let recent = &reference[ms.saturating_sub(lag)..];
                let lo = recent.iter().copied().fold(x, f64::min);
                let hi = recent.iter().copied().fold(x, f64::max);
                let error = (actual - actual.clamp(lo, hi)).abs();
                worst = worst.max(error);
                wrong = if error > 2.0 { wrong + 1 } else { 0 };
                longest = longest.max(wrong);
            }
        }
        assert!(self.sim.disagreement().is_none(), "{}", self.sim.report());
        let end = self.visible_x().unwrap();
        println!(
            "expected {}, actual {end}, worst {worst}, wrong {longest} ms",
            reference.last().unwrap()
        );
        ((end - reference.last().unwrap()).abs(), longest)
    }
}

#[test]
fn a_delayed_return_across_both_displays_keeps_the_end_of_the_stroke() {
    // Two ms each way and the receiver playing the datagrams 60 ms late.
    let mut run = Run::new(62, 2);
    run.start_on_left();
    let (error, wrong) = run.stroke(&[80.0; 55]);
    let largest = run.sim.nodes[B]
        .mock
        .injected()
        .iter()
        .filter_map(|event| match event {
            crate::mock::InjectedEvent::MoveRel { dx, .. } => Some(dx.abs()),
            _ => None,
        })
        .fold(0.0, f64::max);
    println!("largest return step {largest}");
    assert_eq!(run.cursor_host(), C);
    // The hand really did travel this far. Preserve it, including the tail on C.
    assert_eq!(largest, 3920.0);
    let mac = &run.sim.nodes[B];
    mac.shared().input_gauges.shutdown();
    let rows = std::fs::read_to_string(mac.dir.join(crate::input_gauges::FILE_NAME)).unwrap();
    let mut lines = rows.lines();
    let names: Vec<_> = lines.next().unwrap().split('\t').collect();
    let col = |name: &str| names.iter().position(|c| *c == name).unwrap();
    assert!(
        lines.any(|row| {
            let fields: Vec<_> = row.split('\t').collect();
            fields[col("left_again")] == "1"
                && fields[col("travel_steps")] != "0"
                && fields[col("travel_max_units")] == "3920"
        }),
        "{rows}"
    );
    assert!(error <= 2.0 && wrong < 100);
}

#[test]
fn a_sharp_return_and_a_shaking_hand_follow_one_wide_desktop() {
    for delay in [0, 2, 8, 20, 50, 100] {
        for playout in [0, 60] {
            let mut run = Run::new(delay + playout, delay);
            for (name, reports) in [
                ("steady", vec![5.0; 160]),
                ("stop at border", vec![80.0; 5]),
                ("keep moving", [vec![80.0; 6], vec![2.0; 240]].concat()),
                (
                    "shake",
                    [vec![10.0; 50], [vec![-5.0; 40], vec![5.0; 40]].concat().repeat(6)].concat(),
                ),
            ] {
                run.start_on_left();
                print!("{delay}+{playout} {name}: ");
                let (error, wrong) = run.stroke(&reports);
                // An echo that ends five units beyond the edge still meets the
                // eight-unit guard on either side. Two such turns cost ten units.
                if name == "shake" && delay * 2 + playout == 100 {
                    assert!(error <= 10.0);
                } else {
                    assert!(error <= 2.0 && wrong < 100);
                }
                assert_ne!(run.cursor_host(), C);
            }
        }
    }
}

#[test]
fn carry_without_an_echo_follows_a_delayed_straight_stroke() {
    let mut run = Run::new(62, 2);
    run.sim.nodes[A].hot().session.set_handoff_echo(false);
    run.start_on_left();
    let (error, wrong) = run.stroke(&[80.0; 55]);
    assert_eq!(run.cursor_host(), C);
    // 0.8.5 carry alone: A learns that focus moved on before its last
    // datagram arrives. This old limit is one report here, not a whole screen.
    assert!(error <= 80.0);
    println!("without echo: wrong for {wrong} ms");
}

#[test]
fn the_same_delayed_stroke_from_the_right_keeps_its_tail() {
    let mut run = Run::new(62, 2);
    run.home(B2, 979.0, 980.0);
    for _ in 0..25 {
        run.hand(20.0);
        run.pass(2);
    }
    run.pass(300);
    assert_eq!(run.cursor_host(), C);
    assert_eq!(run.visible_x(), Some(4039.0));
    let (error, wrong) = run.stroke(&[-80.0; 55]);
    assert_eq!(run.cursor_host(), A);
    assert!(error <= 2.0 && wrong < 100);
}

#[test]
fn a_sharp_return_with_no_echo_keeps_two_computer_travel() {
    let mut run = Run::new(62, 2);
    run.sim.nodes[A].hot().session.set_handoff_echo(false);
    run.start_on_left();
    let (error, wrong) = run.stroke(&[80.0; 20]);
    assert_eq!(run.cursor_host(), B);
    assert!(error <= 2.0 && wrong < 100);
}
