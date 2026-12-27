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
//! With [`Extra::Jumps`] every scenario is followed by jump keys: from where the hand left the
//! cursor to every other computer and back, and once more with a jump pressed in the instant
//! the border is crossed. With [`Extra::Pinned`] the gesture is played against "Stay here", where
//! every border is a wall. Without either the bench does exactly what it did before.
//!
//! The hand does not tick in step with the link: every report is late by a different part of
//! its interval ([`jitter`]). And one known race is told apart from everything else: a
//! report of the driver's own device that falls inside a hand-over of the cursor to that
//! computer ([`report_in_handover`]). Such a play is played again, see [`Rig::run`].
//!
//! Everything here is simulated. What the models leave out: the real window server and input hooks, pointer acceleration, DPI rounding, uneven screen layouts, real packet loss.

use super::*;
use crate::engine::test_link::LinkShape;
use crate::mock::{MacFilter, MacStandstill, MacWarp, MockHandle, OsPointerModel};
use seam_proto::Button;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// The same computers with a pointer speed of their own, driven by random hands.
#[path = "feel_bench.rs"]
mod feel_bench;

/// First tries only: the way home to a Mac, with reports the bench does not make.
#[path = "return_crossing.rs"]
mod return_crossing;

const W: f64 = 1440.0;
const H: f64 = 900.0;
/// How far the result may be from the reference model, per axis.
pub(super) const TOLERANCE: f64 = 2.0;

/// A hand-over of the cursor to a computer, as its mock sees it: the grab is released, the
/// cursor is placed at the entry point, and the travel that comes with it (the remainder of
/// the crossing move, the echoed travel) is applied in relative moves right behind. The
/// computer's session takes the cursor a little before the placement, which is how long
/// before it a report can already be caught in the hand-over; the tail covers a move that is
/// recorded while it is still being applied.
const HANDOVER_LEAD: Duration = Duration::from_micros(150);
const HANDOVER_TAIL: Duration = Duration::from_micros(100);
/// The relative moves of a hand-over follow the placement within this time.
const HANDOVER_MOVES: Duration = Duration::from_millis(1);
/// How often one scenario may be played again because a report fell inside a hand-over.
const HANDOVER_REPLAYS: u32 = 3;

/// Whether one of the driver's reports (`reports`: when each went into the system and when it
/// came back) overlaps a hand-over of the cursor to the driver's own computer (`injected`:
/// what that computer's mock was made to do, and when).
///
/// What the engine does with such a report is known and was left alone (recorded as
/// "the one hardware sample"): the session has already taken the cursor while the system
/// still holds it at the park point, or the cursor is at the entry point while its travel is
/// still on the way. The report is lost, or it meets the border before the travel that was
/// made before it. That is at most one report in a window of about a tenth of a millisecond,
/// and it is not what this bench is for; but it does move the final position, and near a
/// border the final computer and the number of crossings with it.
pub(super) fn report_in_handover(reports: &[(Instant, Instant)], injected: &[(Instant, InjectedEvent)]) -> bool {
    injected.iter().enumerate().any(|(i, (placed, event))| {
        if !matches!(event, InjectedEvent::MoveAbs { .. }) {
            return false;
        }
        let done = injected[i + 1..]
            .iter()
            .take_while(|(at, _)| *at <= *placed + HANDOVER_MOVES)
            .filter(|(_, event)| matches!(event, InjectedEvent::MoveRel { .. }))
            .last()
            .map_or(*placed, |(at, _)| *at);
        let from = placed.checked_sub(HANDOVER_LEAD).unwrap_or(*placed);
        let to = done + HANDOVER_TAIL;
        reports.iter().any(|(start, end)| *start <= to && *end >= from)
    })
}

const MAC: OsPointerModel = OsPointerModel::MacOs {
    warp: MacWarp::JumpInNextEvent,
    filter: MacFilter::Current,
};
const WIN: OsPointerModel = OsPointerModel::Windows { stale_sample: true };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Link {
    Clean,
    /// Everything arrives this many milliseconds late.
    Delayed(u64),
    /// The `bursts` profile: the radio keeps leaving for 60 to 95 ms.
    Bursts,
    /// The multipath prototype on that link with a cable beside it: motion is on time, the
    /// control stream is as late as the radio makes it.
    MotionAhead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hand {
    Mouse125,
    Mouse1000,
    Trackpad,
}

const HANDS: [Hand; 3] = [Hand::Mouse125, Hand::Mouse1000, Hand::Trackpad];

impl Hand {
    /// The reports of one stroke and the time between them.
    pub(super) fn reports(self, dx: f64, dy: f64, ms: u64) -> (Duration, Vec<(f64, f64)>) {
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
pub(super) struct Reference {
    pub(super) hosts: usize,
    pub(super) host: usize,
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) crossings: u64,
    /// "Stay here" is on: no border lets the cursor through.
    pub(super) walled: bool,
}

impl Reference {
    pub(super) fn step(&mut self, dx: f64, dy: f64) {
        let y = (self.y + dy).clamp(0.0, H - 1.0);
        let mut x = self.x + dx;
        // No crossing within four units of a corner.
        let corner = !(4.0..=H - 5.0).contains(&y) || self.walled;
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
    /// Every computer runs the hand-off echo.
    echo: bool,
    /// The computers that behave as 0.8.5: no hand-off echo, no jump keys, no pin.
    old: Vec<usize>,
    extra: std::cell::Cell<Extra>,
    /// The state of the generator behind [`jitter`].
    dice: std::cell::Cell<u64>,
    /// Whether the last step of a scenario failed in a way that a report inside a hand-over
    /// explains, and had such a report ([`report_in_handover`]).
    raced: std::cell::Cell<bool>,
}

/// What a scenario does besides the gesture itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Extra {
    /// Nothing: the bench as it was before jump keys existed.
    None,
    /// The gesture, then jump keys from the driver's keyboard, then the gesture with a jump in
    /// the middle of its first crossing.
    Jumps,
    /// The gesture with "Stay here" on for the computer it starts on.
    Pinned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Plain,
    Pinned,
    /// A jump to this computer is pressed in the instant the first border is crossed.
    Race(usize),
}

/// The modifiers the bench's hotkeys use: not the Shift that a gesture may hold.
const JUMP_MODS: [u16; 3] = [hid::KEY_RIGHT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_RIGHT_SHIFT];

impl Rig {
    /// A row of computers, left to right, each with one 1440x900 screen.
    fn start(models: &[OsPointerModel], combine: bool, link: Link) -> Self {
        Self::start_with(models, combine, link, &[])
    }

    /// The same, with the computers in `old` running without the hand-off echo, as 0.8.5 did.
    fn start_with(models: &[OsPointerModel], combine: bool, link: Link, old: &[usize]) -> Self {
        Self::start_on(models, combine, link, old, None, UdpFaultConfig::default())
    }

    /// Two computers with the multipath prototype switched on in both and `path` as the second
    /// network path between them.
    fn start_multipath(models: &[OsPointerModel; 2], combine: bool, link: Link, path: &SecondPath) -> Self {
        let rig = Self::start_on(models, combine, link, &[], Some(path.addr), UdpFaultConfig::default());
        let udp = |i: usize| rig.hosts[i].engine.udp_listen_addr().expect("in a Space");
        path.join(udp(0), udp(1));
        assert!(
            wait_until(Duration::from_secs(10), || rig.hosts.iter().all(|h| h.engine.live_paths() == 1)),
            "the second path did not come up"
        );
        rig
    }

    fn start_on(
        models: &[OsPointerModel],
        combine: bool,
        link: Link,
        old: &[usize],
        second_path: Option<SocketAddr>,
        udp_fault: UdpFaultConfig,
    ) -> Self {
        let shape = match link {
            Link::Clean => None,
            Link::Delayed(ms) => Some(LinkShape::Delayed(Duration::from_millis(ms))),
            // Start inside the stall episode of the profile.
            Link::Bursts => Some(LinkShape::Bursts(Instant::now() - Duration::from_millis(300))),
            Link::MotionAhead => {
                Some(LinkShape::MotionAhead(Instant::now() - Duration::from_millis(300)))
            }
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
                opts.handoff_echo = !old.contains(&i);
                opts.jump_stay = !old.contains(&i);
                opts.udp_fault = udp_fault;
                if second_path.is_some() {
                    opts.udp_fault.multipath =
                        seam_net::MultipathConfig { enabled: Some(true), announce: second_path };
                }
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

        let rig = Self {
            hosts,
            link,
            combine,
            echo: old.is_empty(),
            old: old.to_vec(),
            extra: std::cell::Cell::new(Extra::None),
            dice: std::cell::Cell::new(0x9E37_79B9_7F4A_7C15),
            raced: std::cell::Cell::new(false),
        };
        rig.settle().expect("the bench starts with one cursor");
        rig
    }

    fn quiet(&self) -> Duration {
        Duration::from_millis(match self.link {
            Link::Clean => 50,
            Link::Delayed(_) => 160,
            Link::Bursts | Link::MotionAhead => 420,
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
        self.play_mode(driver, hand, gesture, start, towards, Mode::Plain)
    }

    fn play_mode(
        &self,
        driver: usize,
        hand: Hand,
        gesture: &Gesture,
        start: usize,
        towards: usize,
        mode: Mode,
    ) -> Result<(), String> {
        self.raced.set(false);
        let dir = if towards > start { 1.0 } else { -1.0 };
        let start_x = if dir > 0.0 { W - 1.0 - gesture.from_edge } else { gesture.from_edge };
        self.go_to(driver, start, start_x, gesture.y)?;
        let (host, x, y) = self.settle()?;
        for h in &self.hosts {
            h.mock.clear_injected();
            h.mock.take_os_swallowed();
        }
        if mode == Mode::Pinned {
            self.pin(host, true)?;
        }
        let mut reference = Reference {
            hosts: self.hosts.len(),
            host,
            x,
            y,
            crossings: 0,
            walled: mode == Mode::Pinned,
        };
        // A jump pressed during the gesture: whether a button was down, so that it was refused.
        let mut jumped: Option<bool> = None;
        let mut button_down = false;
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
        // When each report went into the driver's system and when it came back.
        let mut reported = Vec::new();
        for part in &gesture.parts {
            match *part {
                Stroke { dx, dy, ms } => {
                    let (every, reports) = hand.reports(dx * dir, dy, ms);
                    for (dx, dy) in reports {
                        pace(clock + jitter(&self.dice, every));
                        clock += every;
                        let went = Instant::now();
                        mock.hid(dx, dy);
                        reported.push((went, Instant::now()));
                        // What the operating system itself kept never was pointer travel.
                        if mock.take_os_swallowed() == (0.0, 0.0) {
                            reference.step(dx, dy);
                        }
                        if let (Mode::Race(target), None, true) = (mode, jumped, reference.crossings > 0) {
                            // The border has just been crossed: the grant may still be on its way.
                            for usage in JUMP_MODS {
                                press(CapturedEvent::Key { usage, down: true }, true);
                            }
                            let key = hid::KEY_1 + target as u16;
                            if !mock.emit(CapturedEvent::Key { usage: key, down: true }) {
                                return Err("a jump key reached the system instead of Seam".into());
                            }
                            mock.emit(CapturedEvent::Key { usage: key, down: false });
                            for usage in JUMP_MODS {
                                press(CapturedEvent::Key { usage, down: false }, false);
                            }
                            jumped = Some(button_down);
                        }
                    }
                }
                Pause(ms) => {
                    clock = clock.max(Instant::now()) + Duration::from_millis(ms);
                    pace(clock);
                }
                Part::Button(down) => {
                    pace(clock);
                    button_down = down;
                    press(CapturedEvent::Button { button: Button::Left, down }, down);
                }
                Part::Key(down) => {
                    pace(clock);
                    press(CapturedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down }, down);
                }
            }
        }

        let (host, x, y) = self.settle()?;
        let raced = report_in_handover(&reported, &self.hosts[driver].mock.injected_since(0));
        let mut wrong = Vec::new();
        if mode == Mode::Pinned {
            self.pin(reference.host, false)?;
        }
        // A jump in the middle of the gesture that was not refused: where the rest of the hand's
        // travel ends depends on which of the two focus changes came first, so only the rules
        // that hold in every order are checked here. `jump_round` then checks the places.
        let open = jumped == Some(false);
        // Motion from another computer is cumulative and several reports are applied as one.
        // Where the hand turns round against a wall, the last reports into the wall and the
        // first ones away from it can be one move, and what the wall cut off takes part of
        // the way back with it. This is so at every outer edge of a screen and is no part of
        // the pin; the bench only never drove a remote cursor into a wall before.
        let wall_slack = if mode == Mode::Pinned && driver != reference.host { 40.0 } else { 0.0 };
        if open {
        } else if host != reference.host {
            wrong.push(format!(
                "cursor on computer {host} at ({x:.1}, {y:.1}), expected computer {} at ({:.1}, {:.1})",
                reference.host, reference.x, reference.y
            ));
        } else if !self.position_is_open(gesture)
            && ((x - reference.x).abs() > TOLERANCE + wall_slack || (y - reference.y).abs() > TOLERANCE)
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
        if !open && changes > reference.crossings {
            wrong.push(format!(
                "focus changed {changes} times for {} border crossings",
                reference.crossings
            ));
        }
        let mut stuck = false;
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
                stuck = true;
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            // A lost or late report moves the cursor. It holds no button and no key down.
            self.raced.set(raced && !stuck);
            Err(wrong.join("; "))
        }
    }

    /// Turn "Stay here" on or off on computer `host`, as its tray does, and wait until every
    /// computer that can show it does.
    fn pin(&self, host: usize, on: bool) -> Result<(), String> {
        self.hosts[host].engine.set_stay(on).map_err(|code| format!("pin refused: {code}"))?;
        let want = on.then_some(self.hosts[host].id);
        let shown = || {
            self.hosts
                .iter()
                .enumerate()
                .filter(|(i, _)| !self.old.contains(i))
                .all(|(_, h)| h.engine.snapshot().stay.map(|s| s.host) == want)
        };
        if wait_until(Duration::from_secs(3), shown) {
            Ok(())
        } else {
            Err(format!("the pin on computer {host} ({on}) is not shown everywhere"))
        }
    }

    /// Jump keys from `driver`'s keyboard: from where the cursor rests to every other computer
    /// and back again with "back". Each jump is one focus change, the cursor comes back to the
    /// place it left, nothing is typed anywhere and nothing stays held.
    fn jump_round(&self, driver: usize) -> Result<(), String> {
        // Jump keys are no reports of a pointing device.
        self.raced.set(false);
        if self.old.contains(&driver) {
            // A keyboard of 0.8.5 has no jump keys.
            return Ok(());
        }
        let (rest, x, y) = self.settle()?;
        for h in &self.hosts {
            h.mock.clear_injected();
        }
        let mock = &self.hosts[driver].mock;
        let mut typed = 0i32;
        let mut hotkey = |key: u16| -> Result<(), String> {
            for usage in JUMP_MODS {
                if !mock.emit(CapturedEvent::Key { usage, down: true }) {
                    typed += 1;
                }
            }
            if !mock.emit(CapturedEvent::Key { usage: key, down: true }) {
                return Err(format!("jump key {key:#x} reached the system instead of Seam"));
            }
            mock.emit(CapturedEvent::Key { usage: key, down: false });
            for usage in JUMP_MODS {
                if !mock.emit(CapturedEvent::Key { usage, down: false }) {
                    typed -= 1;
                }
            }
            Ok(())
        };
        let epoch = self.epoch();
        let parks = self.driven_from_park();
        let mut wrong = Vec::new();
        let mut jumps = 0;
        for target in (0..self.hosts.len()).filter(|t| *t != rest) {
            hotkey(hid::KEY_1 + target as u16)?;
            let (host, ..) = self.settle()?;
            if host != target {
                wrong.push(format!("a jump to computer {target} left the cursor on {host}"));
                break;
            }
            hotkey(hid::KEY_GRAVE)?;
            let (host, bx, by) = self.settle()?;
            // A computer of 0.8.5 lands in the middle of its display.
            let (ex, ey) = if self.old.contains(&rest) { (W / 2.0, H / 2.0) } else { (x, y) };
            if host != rest {
                wrong.push(format!("\"back\" left the cursor on {host}, not on {rest}"));
                break;
            } else if (bx - ex).abs() > TOLERANCE || (by - ey).abs() > TOLERANCE {
                wrong.push(format!("back on computer {rest} at ({bx:.1}, {by:.1}), it left ({ex:.1}, {ey:.1})"));
            }
            jumps += 2;
        }
        let changes = self.epoch() - epoch;
        if wrong.is_empty() && changes != jumps {
            wrong.push(format!("focus changed {changes} times for {jumps} jumps"));
        }
        let parked = self.driven_from_park() - parks;
        if parked != 0 {
            wrong.push(format!("a jump drove a cursor from its park point {parked} times"));
        }
        for (i, h) in self.hosts.iter().enumerate() {
            let mut held = if i == driver { typed } else { 0 };
            for event in h.mock.injected() {
                match event {
                    InjectedEvent::Key { usage, .. } if (hid::KEY_1..=hid::KEY_9).contains(&usage) || usage == hid::KEY_GRAVE => {
                        wrong.push(format!("computer {i} was sent the jump key {usage:#x}"));
                    }
                    InjectedEvent::Button { down, .. } | InjectedEvent::Key { down, .. } => {
                        held += if down { 1 } else { -1 };
                    }
                    _ => {}
                }
            }
            if held != 0 {
                wrong.push(format!("computer {i} is left with {held} keys held after the jumps"));
            }
        }
        if wrong.is_empty() {
            Ok(())
        } else {
            Err(wrong.join("; "))
        }
    }

    /// One scenario with what `self.extra` adds to it.
    fn scenario(
        &self,
        driver: usize,
        hand: Hand,
        gesture: &Gesture,
        start: usize,
        towards: usize,
    ) -> Result<(), String> {
        match self.extra.get() {
            Extra::None => self.play(driver, hand, gesture, start, towards),
            Extra::Pinned => {
                // The pin is turned on where the cursor is; a computer of 0.8.5 has none.
                if self.old.contains(&start) {
                    return Ok(());
                }
                self.play_mode(driver, hand, gesture, start, towards, Mode::Pinned)
                    .map_err(|what| format!("pinned: {what}"))?;
                // And with the pin off again the same gesture crosses as always.
                self.play(driver, hand, gesture, start, towards).map_err(|what| format!("after the pin: {what}"))
            }
            Extra::Jumps => {
                self.play(driver, hand, gesture, start, towards)?;
                self.jump_round(driver).map_err(|what| format!("jumps after the gesture: {what}"))?;
                if self.old.contains(&driver) {
                    return Ok(());
                }
                // The computer the jump leads to while the border is crossed: a third one where
                // there is one, else the one the hand is leaving.
                let target = (0..self.hosts.len()).find(|t| *t != start && *t != towards).unwrap_or(start);
                self.play_mode(driver, hand, gesture, start, towards, Mode::Race(target))
                    .map_err(|what| format!("jump during the crossing: {what}"))?;
                self.jump_round(driver).map_err(|what| format!("jumps after the race: {what}"))
            }
        }
    }

    /// Whether only the final computer can be checked, not the position on it: the gestures
    /// that play with the border, and one gap that a computer without the hand-off echo
    /// (0.8.5 and older) still has: on a slow link, travel on its way to a computer that the
    /// cursor has entered and left again within the delay of the link.
    fn position_is_open(&self, gesture: &Gesture) -> bool {
        gesture.loose
            || (!self.echo && self.link != Link::Clean && gesture.name == "fast there and back")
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
                        //
                        // A play in which a report of the driver fell inside a hand-over to
                        // its own computer, and which failed the way such a report explains,
                        // says nothing either way (see `report_in_handover`). It is printed
                        // and played again, a few times at most, and does not use up the one
                        // repeat above: with exact timers and a 1000 Hz hand it happens in
                        // one such hand-over out of a handful.
                        let (mut voided, mut failed) = (0, false);
                        let outcome = loop {
                            let Err(what) = self.scenario(driver, hand, gesture, start, towards) else {
                                break Ok(());
                            };
                            if self.raced.get() && voided < HANDOVER_REPLAYS {
                                voided += 1;
                                eprintln!(
                                    "crossing bench, a report inside a hand-over, played again: \"{}\": {what}",
                                    gesture.name
                                );
                            } else if !failed {
                                failed = true;
                                eprintln!("crossing bench, failed once: \"{}\": {what}", gesture.name);
                            } else {
                                break Err(what);
                            }
                            // Whatever the failed play left behind must not colour the next one.
                            self.reset();
                        };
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

    /// Let go of a pin that a failed play may have left on.
    fn reset(&self) {
        if self.extra.get() != Extra::None {
            for (i, host) in self.hosts.iter().enumerate() {
                if !self.old.contains(&i) && host.engine.snapshot().stay.is_some_and(|s| s.host == host.id) {
                    let _ = host.engine.set_stay(false);
                }
            }
        }
    }

    fn with(self, extra: Extra) -> Self {
        self.extra.set(extra);
        self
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
    /// Only the fast move there and back.
    Back,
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
            Self::Back => name == "fast there and back",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ways {
    Both,
    /// Only away from the driver's own screen.
    Away,
}

/// How late the next report of a device is that reports every `every`: a different part of
/// the interval each time, two milliseconds at most.
///
/// A script that reports exactly on the tick is in step with a simulated link whose delay is
/// the same every time. Whether a report then meets, say, the arrival of a grant is decided
/// by that delay alone: on a machine with exact timers it happens in every play of a scenario
/// or in none, and playing the scenario again shows the same thing again. No real device and
/// no real network keep step like that.
pub(super) fn jitter(dice: &std::cell::Cell<u64>, every: Duration) -> Duration {
    let mut x = dice.get();
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    dice.set(x);
    let span = every.min(Duration::from_millis(2)).as_micros() as u64;
    Duration::from_micros((x >> 11) % span.max(1))
}

/// Sleep until `at`, to the millisecond.
pub(super) fn pace(at: Instant) {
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

#[test]
fn a_report_inside_a_hand_over_is_told_apart_from_one_beside_it() {
    let t0 = Instant::now() + Duration::from_secs(1);
    let us = |n: u64| t0 + Duration::from_micros(n);
    let placed = (us(10_000), InjectedEvent::MoveAbs { display_id: 1, x: 0.0, y: 450.5 });
    let carried = (us(10_020), InjectedEvent::MoveRel { dx: 12.0, dy: 0.0 });
    let echoed = (us(10_070), InjectedEvent::MoveRel { dx: 150.0, dy: 0.0 });
    let later = (us(14_000), InjectedEvent::MoveRel { dx: 3.0, dy: 0.0 });
    let handover = [placed, carried.clone(), echoed.clone(), later];
    let inside = |from: u64, to: u64| report_in_handover(&[(us(from), us(to))], &handover);
    // Caught on its way in: the session has the cursor, the system still parks it.
    assert!(inside(9_900, 9_990));
    // Between the placement and the echoed travel.
    assert!(inside(10_040, 10_050));
    // While the last move of the hand-over is still being applied.
    assert!(inside(10_150, 10_160));
    // Before the hand-over and after it.
    assert!(!inside(9_000, 9_800));
    assert!(!inside(10_200, 10_210));
    // A move well after the placement is motion like any other.
    assert!(!inside(13_950, 13_990));
    // Relative moves without a placement are no hand-over.
    assert!(!report_in_handover(&[(us(10_040), us(10_050))], &[carried, echoed]));
    // Many reports, one of them inside.
    let reports: Vec<_> = (0..30).map(|k| (us(k * 1_000 + 60), us(k * 1_000 + 75))).collect();
    assert!(report_in_handover(&reports, &handover));
    assert!(!report_in_handover(&reports[..10], &handover));
}

/// The lateness of the reports covers the whole interval of a fast device and never reorders
/// two reports.
#[test]
fn reports_are_late_by_a_different_part_of_their_interval_each_time() {
    let dice = std::cell::Cell::new(0x9E37_79B9_7F4A_7C15);
    let late = |every: Duration| jitter(&dice, every).as_micros() as u64;
    let fast: Vec<u64> = (0..400).map(|_| late(Duration::from_millis(1))).collect();
    assert!(fast.iter().all(|us| *us < 1_000), "never a whole interval late");
    for tenth in 0..10 {
        let part = tenth * 100..(tenth + 1) * 100;
        assert!(fast.iter().filter(|us| part.contains(*us)).count() >= 15, "tenth {tenth} of the interval: {fast:?}");
    }
    let slow: Vec<u64> = (0..400).map(|_| late(Duration::from_millis(8))).collect();
    assert!(slow.iter().all(|us| *us < 2_000) && slow.iter().any(|us| *us > 1_800));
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

/// A sharp move made with a Windows computer's own mouse, simulated: the sample that Windows
/// computed before the park and delivered after it was recognised only when the hand had moved
/// 128 units or less in it (0.8.0 to 0.8.6-beta.2). A slow move crosses. A fast one arrives
/// with the distance from the border to the park point on top: the cursor is thrown across
/// the other computer's screen. With today's rule the same gestures are part of
/// `two_computers_every_gesture_with_every_device_and_driver`.
#[test]
fn the_bench_catches_a_sharp_windows_move_measured_before_the_park() {
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
    rig.hosts[1].mock.set_old_stale_sample_rule(true);
    let all = gestures();
    let find = |name: &str| all.iter().find(|g| g.name == name).unwrap();

    rig.play(1, Hand::Mouse125, find("slow drag"), 1, 0)
        .expect("a slow move crossed with the old rule too");

    let leap = rig
        .play(1, Hand::Mouse125, find("fast flick"), 1, 0)
        .expect_err("the old rule must fail the fast flick");
    assert!(leap.contains("travel lost or invented"), "{leap}");
    let (host, x, _) = rig.settle().unwrap();
    assert_eq!(host, 0, "the cursor did cross");
    let expected: f64 = leap
        .split("expected (")
        .nth(1)
        .and_then(|rest| rest.split(',').next())
        .and_then(|x| x.parse().ok())
        .expect("the expected place is in the message");
    assert!(
        expected - x > W / 4.0,
        "thrown on across the screen by about the way to the park point: at {x}, expected {expected}"
    );

    // Today's rule, same rig, same gestures, with both mice. Not with the trackpad script:
    // after a burst of 650 units its next report is some 500 smaller, and a leftover sample
    // that differs from the report before it by more than half the way to the park point is
    // still taken for fresh motion (the limit stated at `sample_from_before_move`).
    rig.hosts[1].mock.set_old_stale_sample_rule(false);
    for name in ["fast flick", "hardest flick", "far overshoot", "flick that ends right after the edge"] {
        for hand in [Hand::Mouse125, Hand::Mouse1000] {
            let gesture = find(name);
            if let Err(what) = rig.play(1, hand, gesture, 1, 0) {
                if !rig.raced.get() || rig.play(1, hand, gesture, 1, 0).is_err() {
                    panic!("{hand:?} {name}: {what}");
                }
            }
        }
    }
    rig.stop();
}

/// A system (or a device) that adds no warp displacement, and a mouse that goes across and
/// at once sharply back: reports of +200, then of -450. Until 0.8.6-beta.2 the park filter went
/// on waiting for the displacement for 400 ms and longer and took the first report back for
/// "displacement plus hand": it went out turned round, and the cursor ended half a screen
/// away on the other computer.
///
/// Known limit, not played here: the trackpad script. Its burst (450) is the crossing report
/// and the report after it (75) is the first at the park point; a drop of more than half the
/// way to the park cannot be told from a displacement, so on such a system the report goes
/// out as 794 and the cursor ends 720 units too far (computer 1 at 218.5 instead of computer
/// 0 at 938.5 in "fast there and back"). With the displacement the same reports are right.
#[test]
fn without_the_warp_displacement_a_sharp_move_back_is_not_turned_round() {
    let plain_mac = OsPointerModel::MacOs { warp: MacWarp::NoJump, filter: MacFilter::Current };
    let across = |dx: f64, ms: u64| Stroke { dx, dy: 0.0, ms };
    let sharp = gesture(
        "sharp there and back",
        300.5,
        450.5,
        vec![across(600.0, 24), across(-900.0, 16), Pause(250), across(-100.0, 16)],
    );
    let all = gestures();
    let back = all.iter().find(|g| g.name == "fast there and back").unwrap();
    let mice = [Hand::Mouse125, Hand::Mouse1000];
    let mut failures = Vec::new();
    let rig = Rig::start(&[plain_mac, WIN], true, Link::Clean);
    for hand in mice {
        for gesture in [&sharp, back] {
            let Err(what) = rig.play(0, hand, gesture, 0, 1) else { continue };
            if rig.raced.get() && rig.play(0, hand, gesture, 0, 1).is_ok() {
                continue;
            }
            failures.push(format!("{hand:?}, {}: {what}", gesture.name));
        }
    }
    rig.run(Set::Fast, &[0], &mice, Ways::Away, &mut failures);
    rig.stop();
    report(failures);
}

/// The other suspects of the 0.8.3 report: a large remainder, the travel carried home, the
/// numbering of the first samples and the entry guard. With a system that adds no warp
/// displacement the 0.8.3 rule and today's engine cross at any speed, over any link, so none of
/// them bounces the cursor on its own.
#[test]
fn without_the_warp_displacement_fast_crossings_work_even_with_the_0_8_3_rule() {
    let ideal_mac = OsPointerModel::MacOs { warp: MacWarp::NoJump, filter: MacFilter::Rule083 };
    let mut failures = Vec::new();
    for link in [Link::Clean, Link::Delayed(30), Link::Bursts] {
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
    let rig = Rig::start(&[MAC, WIN], true, Link::Delayed(30));
    rig.run(Set::Core, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Core, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], false, Link::Delayed(30));
    rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], true, Link::Bursts);
    rig.run(Set::Fast, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Fast, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    report(failures);
}

/// The multipath prototype sends motion over every path while grants and focus messages stay
/// on the one control stream. With a cable beside a radio that keeps leaving, motion then
/// reaches a computer up to a quarter of a second before the grant that belongs with it. The
/// crossing rules must hold in that order of arrival too.
#[test]
fn two_computers_when_motion_runs_ahead_of_the_control_stream() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN], true, Link::MotionAhead);
    rig.run(Set::Core, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Fast, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], false, Link::MotionAhead);
    rig.run(Set::Fast, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

/// A UDP address that passes datagrams between the two computers of a rig: the "other
/// interface" of the multipath prototype. Loopback only; nothing here shows how an operating
/// system routes.
struct SecondPath {
    addr: SocketAddr,
    ends: Arc<Mutex<Option<(SocketAddr, SocketAddr)>>>,
    forwarded: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
}

impl SecondPath {
    fn start() -> Self {
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let addr = socket.local_addr().unwrap();
        let ends = Arc::new(Mutex::new(None::<(SocketAddr, SocketAddr)>));
        let forwarded = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (ends_c, forwarded_c, stop_c) = (ends.clone(), forwarded.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop_c.load(Ordering::Acquire) {
                let Ok((len, src)) = socket.recv_from(&mut buf) else { continue };
                let Some((a, b)) = *ends_c.lock().unwrap() else { continue };
                let dst = if src == a {
                    b
                } else if src == b {
                    a
                } else {
                    continue;
                };
                let _ = socket.send_to(&buf[..len], dst);
                forwarded_c.fetch_add(1, Ordering::Relaxed);
            }
        });
        Self { addr, ends, forwarded, stop }
    }

    fn join(&self, a: SocketAddr, b: SocketAddr) {
        *self.ends.lock().unwrap() = Some((a, b));
    }
}

impl Drop for SecondPath {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// The hand-off echo and the multipath prototype together, which neither was tested with: real
/// engines with `SEAM_MULTIPATH` on in both and a second path that carries a copy of every
/// motion datagram and of every key and button. The gesture and the delays are the ones that
/// lost travel in half of the plays before the echo. Every position is checked, so an echo
/// that was dropped, applied twice or applied to copied motion shows as a wrong position.
#[test]
fn the_handoff_echo_holds_with_input_copied_over_a_second_path() {
    let mut failures = Vec::new();
    for delay in [16, 24] {
        let path = SecondPath::start();
        let rig = Rig::start_multipath(&[MAC, WIN], true, Link::Delayed(delay), &path);
        // What the path carries while nothing moves: probes and their answers.
        let idle = path.forwarded.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
        let idle = path.forwarded.load(Ordering::Relaxed) - idle;
        let (before, began) = (path.forwarded.load(Ordering::Relaxed), Instant::now());
        rig.run(Set::Back, &[0, 1], &HANDS, Ways::Both, &mut failures);
        let (copies, secs) = (path.forwarded.load(Ordering::Relaxed) - before, began.elapsed().as_secs_f64());
        assert!(rig.hosts.iter().all(|h| h.engine.live_paths() == 1), "the second path stayed up");
        let input = copies as f64 - idle as f64 * secs;
        println!("second path, {delay} ms: {copies} datagrams in {secs:.1} s, {idle} a second idle");
        assert!(input > 20.0, "input did travel over the second path: {input:.0} datagrams beyond the probes");
        rig.stop();
    }
    report(failures);
}

/// The same pair of switches on a clean link, all core gestures.
#[test]
fn the_core_gestures_hold_with_input_copied_over_a_second_path() {
    let mut failures = Vec::new();
    let path = SecondPath::start();
    let rig = Rig::start_multipath(&[MAC, WIN], true, Link::Clean, &path);
    rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

/// And with motion ahead of the control stream (what a cable beside a held radio gives),
/// Combine devices off.
#[test]
fn motion_ahead_of_the_control_stream_holds_with_input_copied_over_a_second_path() {
    let mut failures = Vec::new();
    let path = SecondPath::start();
    let rig = Rig::start_multipath(&[MAC, WIN], false, Link::MotionAhead, &path);
    rig.run(Set::Fast, &[0, 1], &HANDS, Ways::Both, &mut failures);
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
    let rig = Rig::start(&[MAC, WIN, MAC], true, Link::Delayed(30));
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

/// A sharp move to the other computer and back that keeps moving after the border, as in the
/// report of 2026-12-22.
fn sharp_and_keeps_moving() -> Gesture {
    let across = |dx: f64, ms: u64| Stroke { dx, dy: 0.0, ms };
    gesture(
        "sharp there and back, and on",
        300.5,
        450.5,
        vec![across(600.0, 24), across(-60.0, 16), across(-1100.0, 200), Pause(250), across(-100.0, 16)],
    )
}

/// The same move, and then away to the other computer again without a pause: the cursor is
/// still being carried when it reaches the border.
fn sharp_and_away_again() -> Gesture {
    let across = |dx: f64, ms: u64| Stroke { dx, dy: 0.0, ms };
    gesture(
        "sharp there and back, and away again",
        300.5,
        450.5,
        vec![across(600.0, 24), across(-60.0, 16), across(-700.0, 120), across(900.0, 160)],
    )
}

/// Play `gesture` with every hand, the Mac driving. Returns the failures that repeat.
fn play_from_the_mac(rig: &Rig, gesture: &Gesture) -> Vec<String> {
    let mut failures = Vec::new();
    for hand in HANDS {
        let Err(what) = rig.play(0, hand, gesture, 0, 1) else { continue };
        rig.reset();
        if let Err(again) = rig.play(0, hand, gesture, 0, 1) {
            failures.push(format!("{hand:?}: {what}; again: {again}"));
        }
        rig.reset();
    }
    failures
}

/// The fault reported on 2026-12-22, simulated under an ASSUMPTION about macOS that nothing has
/// proven (`MacStandstill`): the cursor comes home to the Mac on a sharp move and stands at the
/// border while the hand moves on, until the hand pauses. Without the standstill repair the
/// bench reports the lost travel with every hand. With it the cursor is carried by the hand's
/// own reports and ends where the hand put it.
#[test]
fn a_mac_cursor_that_stands_until_the_hand_pauses_is_carried_home() {
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
    let mac = &rig.hosts[0].mock;
    mac.set_mac_standstill(Some(MacStandstill::UntilPause));
    let sharp = sharp_and_keeps_moving();

    mac.set_standstill_repair(false);
    let stuck = play_from_the_mac(&rig, &sharp);
    assert_eq!(stuck.len(), HANDS.len(), "without the repair every hand loses travel: {stuck:?}");
    assert!(stuck.iter().all(|what| what.contains("travel lost")), "{stuck:?}");

    mac.set_standstill_repair(true);
    let steps = mac.standstill_repair_steps();
    let failures = play_from_the_mac(&rig, &sharp);
    assert!(mac.standstill_repair_steps() > steps, "the repair never acted");
    // A carried cursor leaves over the border as any other.
    let mut failures = failures;
    failures.extend(play_from_the_mac(&rig, &sharp_and_away_again()));
    rig.stop();
    report(failures);
}

/// A cursor that stands while a mouse button is held may be pinned by the program under it (a
/// knob, a 3D orbit): the repair must leave it alone, with both assumed faults, and the row of
/// that way home says why. Simulated: only the repair hears of the button.
#[test]
fn the_standstill_repair_never_acts_while_a_mouse_button_is_held() {
    for standstill in [MacStandstill::UntilPause, MacStandstill::Interval] {
        let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
        let mac = &rig.hosts[0].mock;
        mac.set_mac_standstill(Some(standstill));
        mac.set_standstill_repair(true);
        mac.set_mac_button_held(true);
        // The travel is lost, as without the repair: that is the price, and not checked here.
        let _ = play_from_the_mac(&rig, &sharp_and_keeps_moving());
        let steps = mac.standstill_repair_steps();
        rig.stop();
        assert_eq!(steps, 0, "{standstill:?}: the repair moved a cursor during a drag");
    }
    let row = row_of_the_way_home(Some(MacStandstill::UntilPause), true, true);
    assert_eq!((row["recognised"].as_str(), row["carried"].as_str()), ("0", "0"), "{row:?}");
    assert_eq!((row["repair_end"].as_str(), row["stood"].as_str()), ("button", "0"), "{row:?}");
}

/// The same fault as the suppression interval of the park warp would make it, again an
/// ASSUMPTION: the cursor stands until 250 ms after the warp, and associating mouse and cursor
/// again ends it. The repair's first step cures it and makes up for the reports that stood.
#[test]
fn a_mac_cursor_that_stands_for_the_warp_interval_is_freed_by_associating_again() {
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
    let mac = &rig.hosts[0].mock;
    mac.set_mac_standstill(Some(MacStandstill::Interval));
    let sharp = sharp_and_keeps_moving();

    mac.set_standstill_repair(false);
    let stuck = play_from_the_mac(&rig, &sharp);
    assert_eq!(stuck.len(), HANDS.len(), "without the repair every hand loses travel: {stuck:?}");

    mac.set_standstill_repair(true);
    let failures = play_from_the_mac(&rig, &sharp);
    rig.stop();
    report(failures);
}

/// Play the sharp move with a trackpad on a fresh pair of computers and return the row that
/// `cursor-return.tsv` on the Mac has for the cursor's way home, by column name.
fn row_of_the_way_home(
    standstill: Option<MacStandstill>,
    repair: bool,
    button_held: bool,
) -> std::collections::HashMap<String, String> {
    use crate::cursor_return_diagnostics::{header, FILE_NAME};
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
    let mac = &rig.hosts[0].mock;
    mac.set_mac_standstill(standstill);
    mac.set_standstill_repair(repair);
    mac.set_mac_button_held(button_held);
    // Whether the cursor ends where the hand put it is what the tests above check.
    let _ = rig.play(0, Hand::Trackpad, &sharp_and_keeps_moving(), 0, 1);
    // The watch is closed by the first report after its second is over.
    std::thread::sleep(Duration::from_millis(1100));
    mac.hid(0.0, 0.0);
    let path = rig.hosts[0].dir.join(FILE_NAME);
    let mut content = String::new();
    assert!(
        wait_until(Duration::from_secs(5), || {
            content = std::fs::read_to_string(&path).unwrap_or_default();
            content.lines().last().is_some_and(|line| line.ends_with("\ttime\t") || line.contains("\ttime\t"))
        }),
        "no row for the way home in {content:?}"
    );
    rig.stop();
    let mut lines = content.lines();
    let names = lines.next().unwrap();
    assert_eq!(names, header().trim_end());
    let last = lines.last().unwrap();
    assert!(
        last.split('\t').all(|c| !c.is_empty()
            && c.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() || b == b'_' || b == b'-')),
        "a row holds numbers and fixed words only: {last:?}"
    );
    eprintln!("cursor-return row, {standstill:?}, repair {repair}:\n{names}\n{last}");
    names.split('\t').map(str::to_string).zip(last.split('\t').map(str::to_string)).collect()
}

/// What the owner's Mac will write, simulated: the row of a healthy way home, of the assumed
/// fault left alone, of the fault carried and of the fault cured by associating again differ
/// in ways that cannot be mistaken for each other.
#[test]
fn the_row_of_the_way_home_tells_the_healthy_mac_from_each_assumed_fault() {
    let number = |row: &std::collections::HashMap<String, String>, name: &str| -> u64 {
        row[name].parse().unwrap_or_else(|_| panic!("{name} = {:?}", row[name]))
    };

    let healthy = row_of_the_way_home(None, true, false);
    assert_eq!(number(&healthy, "stood"), 0, "{healthy:?}");
    assert_eq!((healthy["recognised"].as_str(), healthy["repair_end"].as_str()), ("0", "followed"));
    assert_eq!(healthy["gap_before_follow_ms"], "-");

    // The fault with the repair off: many reports stood, until the hand paused.
    let left_alone = row_of_the_way_home(Some(MacStandstill::UntilPause), false, false);
    assert!(number(&left_alone, "longest_run") >= 10, "{left_alone:?}");
    assert!(number(&left_alone, "gap_before_follow_ms") >= 200, "{left_alone:?}");
    assert_eq!((left_alone["recognised"].as_str(), left_alone["carried"].as_str()), ("0", "0"));
    assert_eq!(left_alone["repair_end"], "-");

    // The same fault with the repair: recognised and carried, until the hand paused.
    let carried = row_of_the_way_home(Some(MacStandstill::UntilPause), true, false);
    assert_eq!((carried["recognised"].as_str(), carried["reassociated"].as_str()), ("1", "1"));
    assert!(number(&carried, "carried") >= 10, "{carried:?}");
    assert!(number(&carried, "gap_before_follow_ms") >= 200, "{carried:?}");
    assert_eq!(carried["repair_end"], "followed");

    // The interval: recognised, cured by associating, nothing carried, no pause needed.
    let cured = row_of_the_way_home(Some(MacStandstill::Interval), true, false);
    assert_eq!((cured["recognised"].as_str(), cured["carried"].as_str()), ("1", "0"));
    assert!(number(&cured, "longest_run") <= 4, "{cured:?}");
    assert!(number(&cured, "gap_before_follow_ms") < 50, "{cured:?}");
    assert_eq!(cured["repair_end"], "followed");
}

/// A Mac without the assumed fault: the repair is armed at every release and never does
/// anything, with every gesture of the core set and with the sharp move above.
#[test]
fn the_standstill_repair_does_nothing_on_a_mac_whose_cursor_follows() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
    rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
    failures.extend(play_from_the_mac(&rig, &sharp_and_keeps_moving()));
    let steps = rig.hosts[0].mock.standstill_repair_steps();
    rig.stop();
    assert_eq!(steps, 0, "the repair acted on a cursor that was not standing");
    report(failures);
}

/// The cursor goes to another computer and straight back, over a link about as slow as a
/// display frame. What the driver sent before it heard that the cursor was coming home used to
/// return a round trip later: the hand had turned by then, the driver crossed again from a
/// position that was not complete, and travel was lost (half of these plays at 16 ms, simulated).
/// The hand-off echo settles it at once, with every position checked.
#[test]
fn a_fast_move_there_and_back_over_a_link_of_about_a_frame_loses_no_travel() {
    let mut failures = Vec::new();
    for delay in [16, 20, 24] {
        let rig = Rig::start(&[MAC, WIN], true, Link::Delayed(delay));
        for _ in 0..2 {
            rig.run(Set::Back, &[0, 1], &HANDS, Ways::Both, &mut failures);
        }
        rig.stop();
    }
    let rig = Rig::start(&[MAC, WIN, MAC], false, Link::Delayed(18));
    rig.run(Set::Back, &[0, 1, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

/// One computer still runs 0.8.5: it sends no beacon and no echo, and ignores both. Crossing
/// works as it did between two computers on 0.8.5.
#[test]
fn a_computer_without_the_handoff_echo_crosses_as_0_8_5_did() {
    let mut failures = Vec::new();
    for old in [0, 1] {
        let rig = Rig::start_with(&[MAC, WIN], true, Link::Delayed(30), &[old]);
        rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
        rig.stop();
    }
    let rig = Rig::start_with(&[WIN, MAC, WIN], false, Link::Clean, &[1]);
    rig.run(Set::Fast, &[0, 1, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

// ---- Jump keys and "Stay here" in the same scenarios ----
//
// Each test below is one of the rigs above with `Extra::Jumps` or `Extra::Pinned`. The tests
// above run with `Extra::None`, where not one line of the bench differs from before.

#[test]
fn jumps_two_computers_every_device_and_driver() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean).with(Extra::Jumps);
    rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], false, Link::Clean).with(Extra::Jumps);
    rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

#[test]
fn jumps_two_computers_over_delayed_and_bursty_links() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN], true, Link::Delayed(30)).with(Extra::Jumps);
    rig.run(Set::Core, &[0], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Fast, &[1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], false, Link::Delayed(30)).with(Extra::Jumps);
    rig.run(Set::Fast, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], true, Link::Bursts).with(Extra::Jumps);
    rig.run(Set::Fast, &[0], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], true, Link::MotionAhead).with(Extra::Jumps);
    rig.run(Set::Fast, &[0], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

#[test]
fn jumps_three_computers_each_as_driver() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[WIN, MAC, WIN], true, Link::Clean).with(Extra::Jumps);
    rig.run(Set::Core, &[1], &HANDS, Ways::Both, &mut failures);
    rig.run(Set::Fast, &[0, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[WIN, MAC, WIN], false, Link::Clean).with(Extra::Jumps);
    rig.run(Set::Fast, &[0, 1, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN, MAC], true, Link::Delayed(30)).with(Extra::Jumps);
    rig.run(Set::Fast, &[0, 1], &HANDS, Ways::Away, &mut failures);
    rig.stop();
    report(failures);
}

/// One computer is of 0.8.5: jumps to it and past it work, its own keyboard has none.
#[test]
fn jumps_with_a_computer_of_0_8_5() {
    let mut failures = Vec::new();
    for old in [0, 1] {
        let rig = Rig::start_with(&[MAC, WIN], true, Link::Delayed(30), &[old]).with(Extra::Jumps);
        rig.run(Set::Fast, &[0, 1], &HANDS, Ways::Both, &mut failures);
        rig.stop();
    }
    let rig = Rig::start_with(&[WIN, MAC, WIN], false, Link::Clean, &[1]).with(Extra::Jumps);
    rig.run(Set::Fast, &[0, 1, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}

#[test]
fn pinned_every_gesture_stops_at_the_border_and_crosses_again_afterwards() {
    let mut failures = Vec::new();
    let rig = Rig::start(&[MAC, WIN], true, Link::Clean).with(Extra::Pinned);
    rig.run(Set::Core, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[WIN, MAC, WIN], false, Link::Clean).with(Extra::Pinned);
    rig.run(Set::Fast, &[0, 1, 2], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    let rig = Rig::start(&[MAC, WIN], true, Link::Delayed(30)).with(Extra::Pinned);
    rig.run(Set::Fast, &[0, 1], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    // The pinned computer is new, the one whose mouse pushes against its border is of 0.8.5.
    let rig = Rig::start_with(&[MAC, WIN], true, Link::Clean, &[0]).with(Extra::Pinned);
    rig.run(Set::Fast, &[0], &HANDS, Ways::Both, &mut failures);
    rig.stop();
    report(failures);
}
