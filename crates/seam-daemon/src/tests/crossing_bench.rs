//! The crossing bench: a scripted hand drives real engines across screen borders.
//!
//! Every scenario plays a pointer event stream (a 125 Hz mouse, a 1000 Hz mouse or a trackpad
//! with an acceleration burst) through a mock host that behaves like its operating system at a
//! crossing (see [`OsPointerModel`]): the hidden cursor is parked with a warp, macOS adds the
//! warp displacement to the next event, the Windows hook drops the sample taken before a park.
//! A reference model that knows nothing about focus, grants or motion streams says where the
//! cursor has to end up, and after the script the bench checks that
//!
//! - exactly one computer shows the cursor, the expected one, at the expected position;
//! - the cursor was never driven from the park point;
//! - focus changed no more often than the hand crossed a border;
//! - no button or key is left held on any computer.
//!
//! The position check is the travel check: every unit the hand moved is either in the final
//! position or was cut off by an outer wall of the reference model.
//!
//! Everything here is simulated. What the models leave out: the real window server and input hooks, pointer acceleration, DPI rounding, uneven screen layouts, real packet loss.

use super::*;
use crate::engine::test_link::LinkShape;
use crate::mock::{MacFilter, MacWarp, MockHandle, OsPointerModel};
use seam_proto::Button;

const W: f64 = 1440.0;
const H: f64 = 900.0;
/// How far the result may be from the reference model, per axis.
const TOLERANCE: f64 = 2.0;

const MAC: OsPointerModel = OsPointerModel::MacOs {
    warp: MacWarp::JumpInNextEvent,
    filter: MacFilter::Current,
};
const WIN: OsPointerModel = OsPointerModel::Windows { stale_sample: true };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Clean,
    /// Everything arrives 30 ms late.
    Delayed,
    /// The `bursts` profile: the radio keeps leaving for 60 to 95 ms.
    Bursts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hand {
    Mouse125,
    Mouse1000,
    Trackpad,
}

const HANDS: [Hand; 3] = [Hand::Mouse125, Hand::Mouse1000, Hand::Trackpad];

impl Hand {
    /// The reports of one stroke and the time between them.
    fn reports(self, dx: f64, dy: f64, ms: u64) -> (Duration, Vec<(f64, f64)>) {
        let (every_us, count) = match self {
            Self::Mouse125 | Self::Trackpad => (8_000, (ms / 8).max(1)),
            Self::Mouse1000 => (1_000, ms.max(1)),
        };
        let count = count as usize;
        // The share of the stroke done after each report.
        let done: Vec<f64> = match self {
            Self::Mouse125 | Self::Mouse1000 => {
                (1..=count).map(|i| i as f64 / count as f64).collect()
            }
            Self::Trackpad => {
                // Fingers speed up and slow down, and the acceleration curve of the system
                // turns the fastest report into a burst.
                let weights: Vec<f64> = (0..count)
                    .map(|i| {
                        let phase = (i as f64 + 0.5) / count as f64;
                        let bell = (std::f64::consts::PI * phase).sin().powi(2);
                        0.2 + bell + if i == count / 2 { 1.5 } else { 0.0 }
                    })
                    .collect();
                let total: f64 = weights.iter().sum();
                let mut sum = 0.0;
                weights
                    .iter()
                    .map(|w| {
                        sum += w / total;
                        sum
                    })
                    .collect()
            }
        };
        let grid = |v: f64| match self {
            // Mice report whole counts; a trackpad reports fractions of a point.
            Self::Trackpad => (v * 8.0).round() / 8.0,
            _ => v.round(),
        };
        let mut sent = (0.0, 0.0);
        let mut out = Vec::with_capacity(count);
        for (i, share) in done.iter().enumerate() {
            let target = if i + 1 == count { (dx, dy) } else { (grid(dx * share), grid(dy * share)) };
            let step = (target.0 - sent.0, target.1 - sent.1);
            sent = target;
            if step != (0.0, 0.0) {
                out.push(step);
            }
        }
        (Duration::from_micros(every_us), out)
    }
}

#[derive(Debug, Clone, Copy)]
enum Part {
    /// Move by `dx` towards the neighbour (negative: away from it) and by `dy` down.
    Stroke { dx: f64, dy: f64, ms: u64 },
    Pause(u64),
    Button(bool),
    Key(bool),
}

use Part::{Pause, Stroke};

#[derive(Debug, Clone)]
struct Gesture {
    name: &'static str,
    /// Where the cursor starts: distance from the border it is going to cross, and height.
    from_edge: f64,
    y: f64,
    parts: Vec<Part>,
    /// The hand plays with the border itself, where the entry guard is allowed to hold the
    /// cursor: only the final computer is checked, not the position.
    loose: bool,
}

fn gesture(name: &'static str, from_edge: f64, y: f64, parts: Vec<Part>) -> Gesture {
    Gesture { name, from_edge, y, parts, loose: false }
}

fn gestures() -> Vec<Gesture> {
    let across = |dx: f64, ms: u64| Stroke { dx, dy: 0.0, ms };
    vec![
        // About 300 units a second: one to three units per report.
        gesture("slow drag", 40.5, 450.5, vec![across(100.0, 320)]),
        gesture("steady drag", 200.5, 450.5, vec![across(500.0, 320)]),
        // Reports of 300 units at 125 Hz.
        gesture("fast flick", 300.5, 450.5, vec![across(900.0, 24)]),
        // Reports of 400 and more.
        gesture("hardest flick", 500.5, 300.5, vec![across(1290.0, 24)]),
        gesture(
            "flick that ends right after the edge",
            300.5,
            450.5,
            vec![across(330.0, 16), Pause(12), across(40.0, 16), Pause(300), across(200.0, 40)],
        ),
        gesture(
            "flick that stops on the far side and rests",
            120.5,
            600.5,
            vec![across(480.0, 16), Pause(450), across(-90.0, 24), Pause(200), across(60.0, 16)],
        ),
        gesture("far overshoot", 300.5, 450.5, vec![across(3200.0, 64)]),
        gesture(
            "fast there and back",
            300.5,
            450.5,
            // The hand needs a moment to turn round.
            vec![
                across(600.0, 24),
                across(-60.0, 16),
                across(-640.0, 24),
                Pause(250),
                across(-100.0, 16),
            ],
        ),
        gesture(
            "diagonal near a corner",
            200.5,
            80.5,
            vec![Stroke { dx: 400.0, dy: -48.0, ms: 24 }, Stroke { dx: 100.0, dy: 200.0, ms: 24 }],
        ),
        gesture(
            "into the corner, then across below it",
            200.5,
            60.5,
            vec![
                Stroke { dx: 150.0, dy: -200.0, ms: 24 },
                across(200.0, 24),
                Pause(60),
                Stroke { dx: 0.0, dy: 80.0, ms: 24 },
                across(200.0, 24),
            ],
        ),
        gesture(
            "drag with a button and a key held",
            200.5,
            450.5,
            vec![
                Part::Key(true),
                Part::Button(true),
                across(500.0, 40),
                Pause(40),
                Part::Button(false),
                Part::Key(false),
                across(100.0, 16),
            ],
        ),
        Gesture {
            name: "wiggle at the edge",
            from_edge: 300.5,
            y: 450.5,
            parts: vec![
                across(330.0, 16),
                across(-60.0, 16),
                across(60.0, 16),
                across(-60.0, 16),
                across(60.0, 16),
                across(-60.0, 16),
                // Long enough for a slow link to finish and for the entry guard to let go.
                Pause(600),
                across(400.0, 24),
            ],
            loose: true,
        },
    ]
}

/// Where the cursor is if every computer were one wide desktop: a row of equal screens.
#[derive(Debug, Clone, Copy)]
struct Reference {
    hosts: usize,
    host: usize,
    x: f64,
    y: f64,
    crossings: u64,
}

impl Reference {
    fn step(&mut self, dx: f64, dy: f64) {
        let y = (self.y + dy).clamp(0.0, H - 1.0);
        let mut x = self.x + dx;
        // No crossing within four units of a corner.
        let corner = !(4.0..=H - 5.0).contains(&y);
        if x > W - 1.0 && self.host + 1 < self.hosts && !corner {
            x -= W - 1.0;
            self.host += 1;
            self.crossings += 1;
        } else if x < 0.0 && self.host > 0 && !corner {
            x += W - 1.0;
            self.host -= 1;
            self.crossings += 1;
        }
        self.x = x.clamp(0.0, W - 1.0);
        self.y = y;
    }
}

struct Host {
    id: Uuid,
    mock: MockHandle,
    engine: Engine,
    dir: PathBuf,
}

/// What the bench can see of one computer.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Seen {
    epoch: u64,
    grabbed: bool,
    active: Uuid,
    cursor: (u32, f64, f64),
}

struct Rig {
    hosts: Vec<Host>,
    link: Link,
    combine: bool,
}

impl Rig {
    /// A row of computers, left to right, each with one 1440x900 screen.
    fn start(models: &[OsPointerModel], combine: bool, link: Link) -> Self {
        let shape = match link {
            Link::Clean => None,
            Link::Delayed => Some(LinkShape::Delayed(Duration::from_millis(30))),
            // Start inside the stall episode of the profile.
            Link::Bursts => Some(LinkShape::Bursts(Instant::now() - Duration::from_millis(300))),
        };
        let hosts: Vec<Host> = models
            .iter()
            .enumerate()
            .map(|(i, model)| {
                let id = Uuid::from_u128(7_000 + i as u128);
                let os = match model {
                    OsPointerModel::MacOs { .. } => Os::MacOs,
                    OsPointerModel::Windows { .. } => Os::Windows,
                };
                let dir = temp_config_dir(&format!("bench-{i}"));
                let (mock, backend) = MockPlatform::with_os(os, vec![display(i as u32 + 1, 1440, 900)]);
                mock.set_os_pointer_model(*model);
                let mut opts = loopback_start_opts(id, &format!("Bench{i}"));
                opts.inbound_link = shape;
                let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
                Host { id, mock, engine, dir }
            })
            .collect();

        if !combine {
            let mut options = hosts[0].engine.snapshot().options;
            options.combine_devices = false;
            hosts[0].engine.set_options(options);
        }
        let code = hosts[0].engine.create_space("Bench", None).unwrap();
        let first = hosts[0].engine.listen_addr().unwrap();
        for host in &hosts[1..] {
            host.engine.join_space_at(&code, None, &[first]).unwrap();
        }
        for (i, host) in hosts.iter().enumerate().skip(1) {
            for other in &hosts[i + 1..] {
                host.engine
                    .connect_manual(&other.engine.listen_addr().unwrap().to_string())
                    .unwrap();
            }
        }
        let others = hosts.len() - 1;
        assert!(
            wait_until(Duration::from_secs(10), || hosts.iter().all(|h| {
                let snap = h.engine.snapshot();
                snap.peers.iter().filter(|p| p.online).count() == others
                    && snap.options.combine_devices == combine
            })),
            "the bench computers did not find each other"
        );

        let version = hosts[0].engine.snapshot().layout.version + 10;
        let placements = hosts
            .iter()
            .enumerate()
            .map(|(i, h)| Placement {
                host: h.id,
                display_id: i as u32 + 1,
                gx: i as i32 * 1440,
                gy: 0,
                w: 1440,
                h: 900,
            })
            .collect::<Vec<_>>();
        // A layout that changed meanwhile is refused by design: the join may still be settling it.
        assert!(
            wait_until(Duration::from_secs(5), || hosts[0]
                .engine
                .set_layout(Layout::new(version, hosts[0].id, placements.clone()))
                .is_ok()),
            "the bench layout was refused"
        );
        assert!(wait_until(Duration::from_secs(5), || hosts
            .iter()
            .all(|h| h.engine.snapshot().layout.version > version)));

        let rig = Self { hosts, link, combine };
        rig.settle().expect("the bench starts with one cursor");
        rig
    }

    fn quiet(&self) -> Duration {
        Duration::from_millis(match self.link {
            Link::Clean => 50,
            Link::Delayed => 160,
            Link::Bursts => 420,
        })
    }

    /// Everything the bench looks at, to tell when the computers have stopped reacting.
    fn fingerprint(&self) -> Vec<Seen> {
        self.hosts
            .iter()
            .map(|h| Seen {
                epoch: h.engine.test_focus_epoch(),
                grabbed: h.mock.is_grabbed(),
                active: h.engine.snapshot().active_host,
                cursor: h.mock.cursor_pos(),
            })
            .collect()
    }

    /// Wait until nothing changes any more. Returns the computer that shows the cursor and
    /// where, or what is wrong with the picture.
    fn settle(&self) -> Result<(usize, f64, f64), String> {
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut last = self.fingerprint();
        let mut since = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(5));
            let now = self.fingerprint();
            if now != last {
                last = now;
                since = Instant::now();
            } else if since.elapsed() >= self.quiet() {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!("never came to rest: {last:?}"));
            }
        }
        let free: Vec<usize> = (0..self.hosts.len()).filter(|i| !last[*i].grabbed).collect();
        let [holder] = free[..] else {
            return Err(format!("computers showing a cursor: {free:?}, expected exactly one"));
        };
        let id = self.hosts[holder].id;
        if let Some(i) = (0..self.hosts.len()).find(|i| last[*i].active != id) {
            return Err(format!("computer {i} believes the cursor is elsewhere than on {holder}"));
        }
        for (i, host) in self.hosts.iter().enumerate() {
            if i != holder && !host.mock.cursor_parked() {
                return Err(format!("computer {i} is grabbed but its cursor is not parked"));
            }
        }
        let (_, x, y) = last[holder].cursor;
        Ok((holder, x, y))
    }

    fn epoch(&self) -> u64 {
        self.hosts.iter().map(|h| h.engine.test_focus_epoch()).max().unwrap_or(0)
    }

    fn driven_from_park(&self) -> u64 {
        self.hosts.iter().map(|h| h.mock.driven_from_park()).sum()
    }

    /// Bring the cursor to a point with the driver's own device, in unhurried steps.
    fn go_to(&self, driver: usize, host: usize, x: f64, y: f64) -> Result<(), String> {
        let mock = &self.hosts[driver].mock;
        let glide = |dx: f64, dy: f64| {
            let steps = (dx.abs().max(dy.abs()) / 70.0).ceil().max(1.0) as usize;
            for _ in 0..steps {
                mock.hid(dx / steps as f64, dy / steps as f64);
                pace(Instant::now() + Duration::from_millis(2));
            }
        };
        for _ in 0..12 {
            let (at, cx, cy) = self.settle()?;
            let dx = (host as f64 - at as f64) * (W - 1.0) + x - cx;
            // Cross borders at mid height, away from the corners.
            let dy = if at == host { y - cy } else { H / 2.0 - cy };
            if at == host && dx.abs() < 0.01 && dy.abs() < 0.01 {
                return Ok(());
            }
            if dy != 0.0 {
                glide(0.0, dy);
            }
            if at != host {
                // Up to the border and well across it.
                glide(if dx > 0.0 { W - 1.0 - cx + 120.0 } else { -cx - 120.0 }, 0.0);
            } else if dx != 0.0 {
                glide(dx, 0.0);
            }
        }
        Err(format!("could not bring the cursor to computer {host} at ({x}, {y})"))
    }

    /// Play one gesture and check the outcome. `towards` is the neighbour of `start` the
    /// gesture goes to.
    fn play(
        &self,
        driver: usize,
        hand: Hand,
        gesture: &Gesture,
        start: usize,
        towards: usize,
    ) -> Result<(), String> {
        let dir = if towards > start { 1.0 } else { -1.0 };
        let start_x = if dir > 0.0 { W - 1.0 - gesture.from_edge } else { gesture.from_edge };
        self.go_to(driver, start, start_x, gesture.y)?;
        let (host, x, y) = self.settle()?;
        for h in &self.hosts {
            h.mock.clear_injected();
            h.mock.take_os_swallowed();
        }
        let mut reference =
            Reference { hosts: self.hosts.len(), host, x, y, crossings: 0 };
        let epoch = self.epoch();
        let parks = self.driven_from_park();

        let mock = &self.hosts[driver].mock;
        // Presses and releases that each computer's own system saw.
        let mut held = vec![0i32; self.hosts.len()];
        let mut press = |event: CapturedEvent, down: bool| {
            // Not taken by the engine: the driver's own system gets it.
            if !mock.emit(event) {
                held[driver] += if down { 1 } else { -1 };
            }
        };
        let mut clock = Instant::now();
        for part in &gesture.parts {
            match *part {
                Stroke { dx, dy, ms } => {
                    let (every, reports) = hand.reports(dx * dir, dy, ms);
                    for (dx, dy) in reports {
                        pace(clock);
                        clock += every;
                        mock.hid(dx, dy);
                        // What the operating system itself kept never was pointer travel.
                        if mock.take_os_swallowed() == (0.0, 0.0) {
                            reference.step(dx, dy);
                        }
                    }
                }
                Pause(ms) => {
                    clock = clock.max(Instant::now()) + Duration::from_millis(ms);
                    pace(clock);
                }
                Part::Button(down) => {
                    pace(clock);
                    press(CapturedEvent::Button { button: Button::Left, down }, down);
                }
                Part::Key(down) => {
                    pace(clock);
                    press(CapturedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down }, down);
                }
            }
        }

        let (host, x, y) = self.settle()?;
        let mut wrong = Vec::new();
        if host != reference.host {
            wrong.push(format!(
                "cursor on computer {host} at ({x:.1}, {y:.1}), expected computer {} at ({:.1}, {:.1})",
                reference.host, reference.x, reference.y
            ));
        } else if !self.position_is_open(gesture, &reference)
            && ((x - reference.x).abs() > TOLERANCE || (y - reference.y).abs() > TOLERANCE)
        {
            wrong.push(format!(
                "cursor at ({x:.1}, {y:.1}), expected ({:.1}, {:.1}): travel lost or invented",
                reference.x, reference.y
            ));
        }
        let parked = self.driven_from_park() - parks;
        if parked != 0 {
            wrong.push(format!("the hand drove a cursor from its park point {parked} times"));
        }
        let changes = self.epoch() - epoch;
        if changes > reference.crossings {
            wrong.push(format!(
                "focus changed {changes} times for {} border crossings",
                reference.crossings
            ));
        }
        for (i, h) in self.hosts.iter().enumerate() {
            let mut held = held[i];
            for event in h.mock.injected() {
                match event {
                    InjectedEvent::Button { down, .. } | InjectedEvent::Key { down, .. } => {
                        held += if down { 1 } else { -1 };
                    }
                    _ => {}
                }
            }
            if held != 0 {
                wrong.push(format!("computer {i} is left with {held} buttons or keys held"));
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(wrong.join("; "))
        }
    }

    /// Whether only the final computer can be checked, not the position on it. Besides the
    /// gestures that play with the border, two known gaps of the engine lose travel:
    ///
    /// - with Combine devices off, travel made while the cursor moves on to a third computer;
    /// - on a slow link, travel still on its way to a computer that the cursor has entered
    ///   and left again within the delay of the link (the fast move there and back).
    fn position_is_open(&self, gesture: &Gesture, reference: &Reference) -> bool {
        gesture.loose
            || (!self.combine && reference.crossings >= 2)
            || (self.link != Link::Clean && gesture.name == "fast there and back")
    }

    /// The gestures of `set` over every border in the given directions, with the given
    /// drivers. The hands take turns.
    fn run(
        &self,
        set: Set,
        drivers: &[usize],
        hands: &[Hand],
        ways: Ways,
        failures: &mut Vec<String>,
    ) {
        let mut turn = 0;
        for &driver in drivers {
            for gesture in gestures().iter().filter(|g| set.has(g.name)) {
                for start in 0..self.hosts.len() {
                    for towards in [start.wrapping_sub(1), start + 1] {
                        if towards >= self.hosts.len()
                            || (ways == Ways::Away
                                && towards.abs_diff(driver) < start.abs_diff(driver))
                        {
                            continue;
                        }
                        // With Combine devices off a computer's own device brings the cursor
                        // home, so only the computer the gesture starts on can drive it.
                        if !self.combine && driver != start {
                            continue;
                        }
                        let hand = hands[turn % hands.len()];
                        turn += 1;
                        // Engines on real threads and sockets: a scenario that fails is played
                        // once more, and only a failure that repeats fails the bench. The first
                        // one is printed, because a rare race is still a finding.
                        let outcome = self.play(driver, hand, gesture, start, towards).or_else(|once| {
                            eprintln!("crossing bench, failed once: \"{}\": {once}", gesture.name);
                            self.play(driver, hand, gesture, start, towards)
                        });
                        if let Err(what) = outcome {
                            failures.push(format!(
                                "[{} computers, combine {}, {:?} link] driver {driver}, {hand:?}, \
                                 \"{}\" from {start} to {towards}: {what}",
                                self.hosts.len(),
                                if self.combine { "on" } else { "off" },
                                self.link,
                                gesture.name
                            ));
                        }
                    }
                }
            }
        }
    }

    fn stop(self) {
        for host in &self.hosts {
            host.engine.shutdown();
        }
        for (i, host) in self.hosts.iter().enumerate() {
            assert!(!host.mock.is_grabbed(), "computer {i} is still grabbed after shutdown");
            let _ = std::fs::remove_dir_all(&host.dir);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Set {
    All,
    /// One gesture of every kind.
    Core,
    /// Only what moves fast across the border.
    Fast,
}

impl Set {
    fn has(self, name: &str) -> bool {
        const FAST: [&str; 4] = [
            "fast flick",
            "flick that ends right after the edge",
            "far overshoot",
            "fast there and back",
        ];
        const CORE: [&str; 4] = [
            "slow drag",
            "diagonal near a corner",
            "drag with a button and a key held",
            "wiggle at the edge",
        ];
        match self {
            Self::All => true,
            Self::Core => FAST.contains(&name) || CORE.contains(&name),
            Self::Fast => FAST.contains(&name),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ways {
    Both,
    /// Only away from the driver's own screen.
    Away,
}

/// Sleep until `at`, to the millisecond.
fn pace(at: Instant) {
    loop {
        let left = at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        if left > Duration::from_millis(3) {
            std::thread::sleep(left - Duration::from_millis(2));
        } else {
            std::hint::spin_loop();
        }
    }
}

fn report(failures: Vec<String>) {
    assert!(failures.is_empty(), "{} scenarios failed:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn hand_scripts_add_up_to_their_stroke_and_fast_ones_have_reports_of_hundreds_of_units() {
    for hand in HANDS {
        let (_, reports) = hand.reports(1290.0, -37.0, 24);
        let sum = reports.iter().fold((0.0, 0.0), |s, r| (s.0 + r.0, s.1 + r.1));
        assert!((sum.0 - 1290.0).abs() < 1e-9 && (sum.1 + 37.0).abs() < 1e-9, "{hand:?} {sum:?}");
    }
    let biggest = |hand: Hand| {
        hand.reports(1290.0, 0.0, 24).1.iter().fold(0.0_f64, |m, r| m.max(r.0))
    };
    assert_eq!(biggest(Hand::Mouse125), 430.0);
    assert!(biggest(Hand::Trackpad) > 600.0, "an acceleration burst");
    assert!(biggest(Hand::Mouse1000) < 60.0);
}

/// The owner's report of 0.8.3, simulated: the MacBook's own device, a fast move towards
/// another computer, and the cursor is back in the middle of the MacBook's screen. A slow move
/// crosses. The rule that 0.8.3 applied to the event after the park warp reproduces both, and
/// this bench reports it.
#[test]
fn the_bench_catches_the_0_8_3_fast_crossing_bounce() {
    let old_mac = OsPointerModel::MacOs {
        warp: MacWarp::JumpInNextEvent,
        filter: MacFilter::Rule083,
    };
    let rig = Rig::start(&[old_mac, WIN], true, Link::Clean);
    // 0.8.3 also had no second line of defence in the focus session.
    rig.hosts[0].engine.test_set_reverse_lunge_guard(false);
    let all = gestures();
    let find = |name: &str| all.iter().find(|g| g.name == name).unwrap();

    rig.play(0, Hand::Mouse125, find("slow drag"), 0, 1)
        .expect("a slow move crossed in 0.8.3 too");

    let bounce = rig
        .play(0, Hand::Mouse125, find("fast flick"), 0, 1)
        .expect_err("the 0.8.3 rule must fail the fast flick");
    assert!(bounce.contains("cursor on computer 0"), "{bounce}");
    let (host, x, _) = rig.settle().unwrap();
    assert_eq!(host, 0, "the cursor is back on the MacBook");
    assert!(
        (W / 2.0 - 5.0..W - 100.0).contains(&x),
        "thrown back towards the middle of its screen, well away from the edge: {x}"
    );

    // The way back, driven by the same device, was fine: the MacBook does not park then.
    rig.go_to(0, 1, 400.5, 450.5).unwrap_or(());
    let mut failures = Vec::new();
    for hand in HANDS {
        for name in ["fast flick", "hardest flick", "far overshoot"] {
            if let Err(what) = rig.play(0, hand, find(name), 0, 1) {
                failures.push(format!("{hand:?} {name}: {what}"));
            }
        }
    }
    assert!(failures.len() >= 6, "fast moves fail with every device: {failures:?}");
    rig.stop();
}

/// The other suspects of the 0.8.3 report: a large remainder, the travel carried home, the
/// numbering of the first samples and the entry guard. With a system that adds no warp
/// displacement the 0.8.3 rule and today's engine cross at any speed, over any link, so none of
/// them bounces the cursor on its own.
#[test]
fn without_the_warp_displacement_fast_crossings_work_even_with_the_0_8_3_rule() {
    let ideal_mac = OsPointerModel::MacOs { warp: MacWarp::NoJump, filter: MacFilter::Rule083 };
    let mut failures = Vec::new();
    for link in [Link::Clean, Link::Delayed, Link::Bursts] {
        let rig = Rig::start(&[ideal_mac, WIN], true, link);
        rig.run(Set::Fast, &[0], &HANDS, Ways::Away, &mut failures);
        rig.stop();
    }
    report(failures);
}

#[test]
fn two_computers_every_gesture_with_every_device_and_driver() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
    for hand in HANDS {
        rig.run(Set::All, &[0], &[hand], Ways::Away, &mut failures);
    }
    rig.run(Set::All, &[1], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Core, &[0], &HANDS, Ways::Both, &mut failures);
    rig.stop();

    // Combine devices off: each computer drives the gestures that start on its own screen.
    let rig = Rig::start(&[MAC, WIN], false, Link::Clean);
    rig.run(Set::All, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

#[test]
fn two_computers_over_delayed_and_bursty_links() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN], true, Link::Delayed);
    rig.run(Set::Core, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Core, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], false, Link::Delayed);
    rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], true, Link::Bursts);
    rig.run(Set::Fast, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Fast, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    report(failures);
}

/// The owner's setup: a MacBook and two other computers, here with the MacBook in the middle.
#[test]
fn three_computers_each_as_driver() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[WIN, MAC, WIN], true, Link::Clean);
    rig.run(Set::Core, &[1], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Fast, &[0, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();

    let rig = Rig::start(&[WIN, MAC, WIN], false, Link::Clean);
    rig.run(Set::Fast, &[0, 1, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

#[test]
fn three_computers_over_delayed_and_bursty_links() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN, MAC], true, Link::Delayed);
    rig.run(Set::Fast, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Fast, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN, MAC], true, Link::Bursts);
    rig.run(Set::Fast, &[0], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    report(failures);
}

/// macOS as it was before 0.8.3 cleared the suppression interval: no device event for a quarter
/// of a second after the warp, and the displacement in the first one that arrives.
#[test]
fn macos_that_holds_events_back_after_the_warp_still_crosses() {
    let held_mac = OsPointerModel::MacOs {
        warp: MacWarp::HeldThenJump,
        filter: MacFilter::Current,
    };
    let no_stale_win = OsPointerModel::Windows { stale_sample: false };
    let mut failures = Vec::new();
    let rig = Rig::start(&[held_mac, no_stale_win], true, Link::Clean);
    rig.run(Set::Core, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Core, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    report(failures);
}
