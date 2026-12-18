//! Crossings between computers that each have their own pointer speed: the rigs, links, systems
//! and hands of the crossing bench, driven by random sequences of steps.
//!
//! The reference model is the sum of the hand's travel. One screen is `(W - 1) / speed` hand
//! units wide for a hand on another computer and `W - 1` for the computer's own, so the place
//! of the cursor follows from the travel alone, whichever way the hand took and however its
//! reports were merged or delayed on the way. It is carried through a whole sequence without
//! being corrected from what the engines did, so a loss that repeats adds up and is seen.
//!
//! The vertical position is a function of the travel only while the cursor stays on one
//! computer: on a slanted way over a border, reports that were merged into one move are split
//! where that move meets the border, not where the hand did. There the bench checks the
//! limits, and the exact height everywhere else.
//!
//! Where the hand crosses a second border before the computers can have heard of the first, the
//! place is counted but not required: that travel is on its way through three computers at once,
//! and the engine does not always bring all of it home, at 100 % either. One such movement is
//! required to be exact on an undisturbed link, because people make it: to the neighbour and
//! straight back.
//!
//! A sequence is made from its seed alone. A failure prints it.
//!
//! - `SEAM_FEEL_STRESS=200` runs that many sequences (a few by default), `SEAM_FEEL_STEPS=40`
//!   sets their length, `SEAM_FEEL_SEED=7` the first seed, `SEAM_FEEL_JOBS=4` how many run at
//!   once.
//! - `SEAM_FEEL_KIND=98` plays only that step of [`Play::step`] (here the cut connection) and
//!   strokes.
//! - `SEAM_FEEL_TRACE=1` prints what every computer was made to do in a failed step.
//! - `SEAM_FEEL_NORMAL=1` plays the same sequences with every speed at 100 %, as a control: what
//!   fails there too is not caused by the speeds.
//!
//! Simulated, like the crossing bench.

use seam_core::feel::{Feel, Speed};

use super::*;

/// The cursor may be this far from the reference, for the rounding of `f32` in a grant.
const EXACT: f64 = 0.02;
/// Strokes end at least this far from a border, where no entry guard holds the cursor.
const CLEAR: f64 = 60.0;
/// The fastest hand, in units a millisecond: 430 in a report every 8 ms, as in the crossing
/// bench. What a Mac's parked cursor adds to a report cannot be told from a much harder one
/// (`seam_platform::warp`).
const HARDEST: f64 = 430.0 / 8.0;

/// SplitMix64.
struct Dice(u64);

impl Dice {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn within(&mut self, from: f64, to: f64) -> f64 {
        from + (to - from) * (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn pick<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

/// Where the cursor has to be, and how fast each computer makes it.
#[derive(Debug, Clone)]
struct Model {
    feel: Vec<Feel>,
    host: usize,
    x: f64,
    y: f64,
}

impl Model {
    fn speed(&self, host: usize, driver: usize) -> f64 {
        if host == driver { 1.0 } else { f64::from(self.feel[host].pointer_speed.percent()) / 100.0 }
    }

    /// Hand units from the left edge of the first screen, for a hand on `driver`.
    fn hand(&self, driver: usize, host: usize, x: f64) -> f64 {
        (0..host).map(|i| (W - 1.0) / self.speed(i, driver)).sum::<f64>() + x / self.speed(host, driver)
    }

    fn at(&self, driver: usize, mut hand: f64) -> (usize, f64) {
        let last = self.feel.len() - 1;
        for host in 0..last {
            let wide = (W - 1.0) / self.speed(host, driver);
            if hand <= wide {
                return (host, (hand * self.speed(host, driver)).max(0.0));
            }
            hand -= wide;
        }
        (last, (hand * self.speed(last, driver)).min(W - 1.0))
    }
}

/// The shortest stroke of `dx`. The burst of a trackpad is three times its average report.
fn quickest(dx: f64) -> u64 {
    16.max((3.0 * dx.abs() / HARDEST) as u64 + 1)
}

/// One movement of the hand.
#[derive(Debug, Clone, Copy)]
struct Move {
    dx: f64,
    dy: f64,
    ms: u64,
    /// Rest after it.
    pause: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Tally {
    sequences: u64,
    steps: u64,
    crossings: u64,
    /// Failed steps in which a report fell inside a hand-over ([`report_in_handover`]).
    raced: u64,
    /// Steps that crossed a second border before the computers could know of the first
    /// ([`Play::gap`]), and how many of them did not end exactly where the travel leads.
    rushed: u64,
    rushed_off: u64,
    /// Lost links after which something stayed down longer than the link took to come back.
    held_late: u64,
}

struct Play {
    rig: Rig,
    model: Model,
    dice: Dice,
    driver: usize,
    normal: bool,
    lossy: bool,
    tally: Tally,
    log: String,
}

/// What one movement did.
struct Done {
    crossings: u64,
    epoch: u64,
    parks: u64,
    held: i32,
    reported: Vec<(Instant, Instant)>,
    /// The shortest time between two crossings.
    apart: Duration,
}

impl Play {
    fn start(seed: u64, normal: bool) -> Self {
        let mut dice = Dice(seed ^ 0x5EA4_FEE1);
        let hosts = if dice.chance(60) { 2 } else { 3 };
        let models: Vec<OsPointerModel> = (0..hosts).map(|_| dice.pick(&[MAC, WIN])).collect();
        let combine = dice.chance(75);
        let link = match dice.below(10) {
            0..=3 => Link::Clean,
            4..=6 => Link::Delayed(4 + dice.below(36) as u64),
            7 | 8 => Link::Bursts,
            _ => Link::MotionAhead,
        };
        let old: Vec<usize> = if dice.chance(20) { vec![dice.below(hosts)] } else { vec![] };
        let lossy = dice.chance(25);
        let fault = if lossy {
            UdpFaultConfig { drop_percent: 20, reorder_depth: 4, seed: seed | 1, ..UdpFaultConfig::default() }
        } else {
            UdpFaultConfig::default()
        };
        let rig = Rig::start_on(&models, combine, link, &old, None, fault);
        rig.dice.set(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut play = Self {
            model: Model { feel: vec![Feel::default(); hosts], host: 0, x: 0.0, y: 0.0 },
            rig,
            dice,
            driver: 0,
            normal,
            lossy,
            tally: Tally { sequences: 1, ..Tally::default() },
            log: String::new(),
        };
        for host in 0..hosts {
            let feel = play.any_feel(host);
            play.set_feel(host, feel);
        }
        play
    }

    fn describe(&self) -> String {
        format!(
            "{} computers, {:?}, combine {}, old {:?}, lossy {}",
            self.rig.hosts.len(),
            self.rig.link,
            self.rig.combine,
            self.rig.old,
            self.lossy
        )
    }

    fn any_feel(&mut self, host: usize) -> Feel {
        let mut percent = || match self.dice.below(6) {
            0 => 100.0,
            1 => 25.0,
            2 => 300.0,
            _ => self.dice.within(25.0, 300.0),
        };
        let (pointer, scroll) = (percent(), percent());
        let (wheel, pad) = (self.dice.chance(50), self.dice.chance(50));
        // A computer of 0.8.5 has no such settings.
        if self.normal || self.rig.old.contains(&host) {
            return Feel::default();
        }
        Feel {
            pointer_speed: Speed::new(pointer),
            scroll_speed: Speed::new(scroll),
            reverse_wheel: wheel,
            reverse_touchpad: pad,
        }
    }

    fn set_feel(&mut self, host: usize, feel: Feel) {
        let engine = &self.rig.hosts[host].engine;
        let mut options = engine.snapshot().options;
        options.feel = feel;
        engine.set_options(options);
        self.model.feel[host] = feel;
    }

    /// Take the place of the cursor from the computers, after a step whose end is not known.
    fn sync(&mut self) -> Result<(), String> {
        let (host, x, y) = self.settle()?;
        (self.model.host, self.model.x, self.model.y) = (host, x, y);
        if !self.rig.combine && self.driver != host {
            // Combine devices off: the next hand on the computer with the cursor drives.
            self.change_driver(host);
        }
        Ok(())
    }

    fn change_driver(&mut self, to: usize) {
        if self.driver != to {
            self.change_hands();
        }
        self.driver = to;
    }

    /// People do not change mice in less. Motion from a computer without the hand-off echo, or
    /// after a way over a third computer, counts as the own hand's for a second after it has
    /// handed the cursor home (a known limit).
    fn change_hands(&self) {
        let quick = self.rig.old.is_empty() && self.rig.hosts.len() == 2;
        std::thread::sleep(Duration::from_millis(if quick { 550 } else { 1_050 }));
    }

    fn settle(&self) -> Result<(usize, f64, f64), String> {
        self.rig.settle()
    }

    /// Bring the cursor well inside its screen, where a step begins.
    fn inside(&mut self) -> Result<(), String> {
        let m = &self.model;
        let (x, y) = (m.x.clamp(CLEAR, W - 1.0 - CLEAR), m.y.clamp(100.0, H - 100.0));
        if (x - m.x).abs() < 1.0 && (y - m.y).abs() < 1.0 {
            return Ok(());
        }
        let speed = m.speed(m.host, self.driver);
        let (dx, dy) = (((x - m.x) / speed).round(), ((y - m.y) / speed).round());
        let done = self.perform(Hand::Mouse125, &[Move { dx, dy, ms: 120, pause: 0 }], |_, _| {});
        self.model.x += dx * speed;
        self.model.y += dy * speed;
        self.check(done, "back inside", true)
    }

    /// How long a crossing takes to be known everywhere.
    fn gap(&self) -> Duration {
        Duration::from_millis(match self.rig.link {
            Link::Clean => 30,
            Link::Delayed(ms) => 2 * ms + 30,
            Link::Bursts | Link::MotionAhead => 250,
        })
    }

    fn any_hand(&mut self) -> Hand {
        self.dice.pick(&HANDS)
    }

    /// A stroke from hand position `from` to somewhere clear of the borders.
    fn stroke_from(&mut self, from: f64, pause: u64) -> Move {
        let host = self.dice.below(self.model.feel.len());
        let x = self.dice.within(CLEAR, W - 1.0 - CLEAR);
        let dx = (self.model.hand(self.driver, host, x) - from).round();
        // No faster than the hardest flick of the crossing bench.
        Move { dx, dy: 0.0, ms: self.dice.pick(&[16, 24, 40, 120, 320]).max(quickest(dx)), pause }
    }

    /// Drive the hand. `at` is called before every report with its number and the hand's own
    /// system. What the system itself swallowed at a park is made up for after the
    /// movement it belongs to.
    fn perform(&self, hand: Hand, moves: &[Move], mut at: impl FnMut(usize, &MockHandle)) -> Done {
        for h in &self.rig.hosts {
            h.mock.clear_injected();
            h.mock.take_os_swallowed();
        }
        let mock = &self.rig.hosts[self.driver].mock;
        // A jump can leave the cursor exactly at the park point. Moving it from there is right.
        let at_park = (self.model.x - W / 2.0).abs() < 1.0 && (self.model.y - H / 2.0).abs() < 1.0;
        let (epoch, parks) = (self.rig.epoch(), self.rig.driven_from_park() + u64::from(at_park));
        let mut reported = Vec::new();
        let mut clock = Instant::now();
        let mut place = self.model.hand(self.driver, self.model.host, self.model.x);
        let mut on = self.model.host;
        let (mut crossings, mut number) = (0, 0);
        let (mut crossed, mut apart) = (None::<Instant>, Duration::MAX);
        let mut missing = (0.0, 0.0);
        let mut todo: std::collections::VecDeque<Move> = moves.iter().copied().collect();
        for _ in 0..moves.len() + 8 {
            let Some(next) = todo.pop_front() else { break };
            let (every, reports) = hand.reports(next.dx, next.dy, next.ms);
            for (dx, dy) in reports {
                pace(clock + jitter(&self.rig.dice, every));
                clock += every;
                at(number, mock);
                number += 1;
                let went = Instant::now();
                mock.hid(dx, dy);
                reported.push((went, Instant::now()));
                let lost = mock.take_os_swallowed();
                missing = (missing.0 + lost.0, missing.1 + lost.1);
                place += dx - lost.0;
                let host = self.model.at(self.driver, place).0;
                if host != on {
                    crossings += host.abs_diff(on) as u64;
                    if host.abs_diff(on) > 1 {
                        apart = Duration::ZERO;
                    }
                    apart = crossed.map_or(apart, |at| apart.min(went - at));
                    crossed = Some(went);
                    on = host;
                }
            }
            clock = clock.max(Instant::now()) + Duration::from_millis(next.pause);
            pace(clock);
            if missing != (0.0, 0.0) {
                let (dx, dy) = std::mem::take(&mut missing);
                todo.push_front(Move { dx, dy, ms: 40, pause: 0 });
            }
        }
        if self.lossy {
            // Motion is cumulative and a lost datagram is made good by the next one. After the
            // last one that is the next movement or, as here, the next click.
            for down in [true, false] {
                mock.emit(CapturedEvent::Button { button: Button::Right, down });
            }
        }
        Done { crossings, epoch, parks, held: 0, reported, apart }
    }

    /// Everything that has to be true after every step, and the place if it is known.
    fn check(&mut self, done: Done, what: &str, exact: bool) -> Result<(), String> {
        self.tally.crossings += done.crossings;
        let settled = self.settle();
        let raced = report_in_handover(&done.reported, &self.rig.hosts[self.driver].mock.injected_since(0));
        self.rig.raced.set(raced);
        let (host, x, y) = settled.map_err(|e| format!("{what}: {e}"))?;
        let mut wrong = Vec::new();
        for (i, h) in self.rig.hosts.iter().enumerate() {
            let held = || {
                let mut held = if i == self.driver { done.held } else { 0 };
                for event in h.mock.injected() {
                    if let InjectedEvent::Button { down, .. } | InjectedEvent::Key { down, .. } = event {
                        held += if down { 1 } else { -1 };
                    }
                }
                held
            };
            // The last release may still be on its way.
            wait_until(Duration::from_secs(2), || held() == 0);
            let held = held();
            if held != 0 {
                wrong.push(format!("computer {i} is left with {held} held"));
                self.rig.raced.set(false);
            }
        }
        let parked = self.rig.driven_from_park().saturating_sub(done.parks);
        if parked != 0 {
            wrong.push(format!("driven from the park point {parked} times"));
        }
        // Travel that a computer of 0.8.5 passes on over two borders: fixed in 0.8.6 only.
        let old_way = !self.rig.old.is_empty() && self.rig.hosts.len() > 2 && done.crossings > 1;
        let home_at_once = what.starts_with("flick") && self.rig.link == Link::Clean;
        let rushed = !home_at_once && done.apart < self.gap();
        if exact && (rushed || old_way) {
            let m = &self.model;
            let off = host != m.host || (x - m.x).abs() > EXACT || (y - m.y).abs() > EXACT;
            self.tally.rushed += 1;
            self.tally.rushed_off += u64::from(off);
            (self.model.host, self.model.x, self.model.y) = (host, x, y);
        } else if self.lossy && done.crossings > 0 {
            // What was lost right before a computer gave the cursor away has no later datagram
            // that makes it good, at any speed. The steps on one screen stay exact: what the
            // next movement still brings in is brought in here.
            if wrong.is_empty() {
                self.catch_up()?;
            }
        } else if exact {
            let m = &self.model;
            if host != m.host || (x - m.x).abs() > EXACT || (y - m.y).abs() > EXACT {
                wrong.push(format!(
                    "cursor on {host} at ({x:.3}, {y:.3}), expected {} at ({:.3}, {:.3})",
                    m.host, m.x, m.y
                ));
            }
            let changes = self.rig.epoch() - done.epoch;
            if changes > done.crossings {
                wrong.push(format!("focus changed {changes} times for {} crossings", done.crossings));
            }
        }
        if wrong.is_empty() {
            return Ok(());
        }
        if std::env::var_os("SEAM_FEEL_TRACE").is_some() {
            self.trace(&done);
        }
        Err(format!("{what}: {}", wrong.join("; ")))
    }

    /// Motion to and fro, so that travel that is only late arrives now and not in a later step.
    fn catch_up(&mut self) -> Result<(), String> {
        for dx in [2.0, -2.0] {
            let (host, x, y) = self.settle()?;
            (self.model.host, self.model.x, self.model.y) = (host, x, y);
            self.perform(Hand::Mouse125, &[Move { dx, dy: 0.0, ms: 40, pause: 60 }], |_, _| {});
        }
        (self.model.host, self.model.x, self.model.y) = self.settle()?;
        Ok(())
    }

    /// What every computer was made to do in this step, and when the hand moved.
    fn trace(&self, done: &Done) {
        let Some((start, _)) = done.reported.first() else { return };
        let ms = |at: Instant| at.saturating_duration_since(*start).as_secs_f64() * 1_000.0;
        let reports: Vec<_> = done.reported.iter().map(|(at, _)| format!("{:.1}", ms(*at))).collect();
        eprintln!("{}\n  hand at {}", self.log, reports.join(" "));
        for (i, h) in self.rig.hosts.iter().enumerate() {
            for (at, event) in h.mock.injected_since(0) {
                eprintln!("  {:8.2} computer {i} {event:?}", ms(at));
            }
        }
    }

    fn step(&mut self) -> Result<(), String> {
        self.rig.raced.set(false);
        self.inside()?;
        let hosts = self.rig.hosts.len();
        let from = self.model.hand(self.driver, self.model.host, self.model.x);
        let kind = match env("SEAM_FEEL_KIND") {
            Some(kind) if self.tally.steps.is_multiple_of(2) => kind as usize,
            // Strokes between, so that the cursor is also on other computers.
            Some(_) => 0,
            None => self.dice.below(100),
        };
        self.log = format!(
            "driver {}, cursor on {} at ({:.1}, {:.1}), speeds {:?}",
            self.driver,
            self.model.host,
            self.model.x,
            self.model.y,
            self.model.feel.iter().map(|f| f.pointer_speed.percent()).collect::<Vec<_>>()
        );
        match kind {
            0..=21 => self.stroke(from),
            22..=35 => self.flick_and_back(from),
            36..=44 => {
                // There and back, two to four times, with hardly a rest at the turns.
                let mut at = from;
                let mut moves = Vec::new();
                for _ in 0..2 + self.dice.below(3) {
                    let pause = self.dice.pick(&[0, 8, 30, 60]);
                    let stroke = self.stroke_from(at, pause);
                    at += stroke.dx;
                    moves.push(stroke);
                }
                let hand = self.any_hand();
                let done = self.perform(hand, &moves, |_, _| {});
                (self.model.host, self.model.x) = self.model.at(self.driver, at);
                // The known gap of a computer without the echo (see `position_is_open`).
                let open = !self.rig.echo && self.rig.link != Link::Clean;
                let outcome = self.check(done, &format!("there and back {moves:?} {hand:?}"), !open);
                if open { outcome.and_then(|()| self.sync()) } else { outcome }
            }
            45..=54 => {
                // Any direction, on one screen.
                let speed = self.model.speed(self.model.host, self.driver);
                let (x, y) = (self.dice.within(CLEAR, W - 1.0 - CLEAR), self.dice.within(100.0, H - 100.0));
                let (dx, dy) = (((x - self.model.x) / speed).round(), ((y - self.model.y) / speed).round());
                let stroke = Move { dx, dy, ms: self.dice.pick(&[16, 80, 320]), pause: 0 };
                let hand = self.any_hand();
                let done = self.perform(hand, &[stroke], |_, _| {});
                self.model.x += dx * speed;
                self.model.y += dy * speed;
                self.check(done, &format!("on one screen {stroke:?} {hand:?} speed {speed}"), true)
            }
            55..=62 => self.slanted(from),
            63..=70 => {
                let host = self.dice.below(hosts);
                let feel = self.any_feel(host);
                self.set_feel(host, feel);
                if self.rig.combine {
                    let driver = self.dice.below(hosts);
                    self.change_driver(driver);
                }
                let done = self.perform(Hand::Mouse125, &[], |_, _| {});
                self.check(done, "settings at rest", true)
            }
            71..=78 => self.change_while_moving(from),
            79..=85 => self.wheel(),
            86..=90 => {
                if self.rig.old.contains(&self.driver) {
                    return Ok(());
                }
                self.rig.jump_round(self.driver).map_err(|e| format!("jump keys: {e}"))?;
                self.sync()
            }
            91..=94 => self.pinned(),
            95..=96 => {
                // Against an outer wall with more travel than any desk has.
                let right = self.dice.chance(50);
                let dx = if right { 60_000.0 } else { -60_000.0 };
                let hand = self.any_hand();
                let done = self.perform(hand, &[Move { dx, dy: 0.0, ms: quickest(dx), pause: 0 }], |_, _| {});
                (self.model.host, self.model.x) = if right { (hosts - 1, W - 1.0) } else { (0, 0.0) };
                self.check(done, &format!("against the wall {dx} {hand:?}"), true)
            }
            97 => self.emergency(from),
            _ => self.link_loss(from),
        }
    }

    /// To the neighbour and straight back, as fast as a hand can turn round.
    fn flick_and_back(&mut self, from: f64) -> Result<(), String> {
        let host = self.model.host;
        let right = host + 1 < self.rig.hosts.len() && (host == 0 || self.dice.chance(50));
        let to = if right { host + 1 } else { host - 1 };
        // Up to the near half of the neighbour, and home to anywhere.
        let deep = self.dice.within(CLEAR, W / 2.0);
        let there = self.model.hand(self.driver, to, if right { deep } else { W - 1.0 - deep });
        let back = self.model.hand(self.driver, host, self.dice.within(CLEAR, W - 1.0 - CLEAR));
        let out = (there - from).round();
        let home = (back - from).round() - out;
        let turn = (home / 8.0).clamp(-60.0, 60.0).round();
        let quick = |dx: f64| Move { dx, dy: 0.0, ms: quickest(dx), pause: 0 };
        let moves = [quick(out), Move { ms: 16, ..quick(turn) }, quick(home - turn)];
        let hand = self.any_hand();
        let done = self.perform(hand, &moves, |_, _| {});
        (self.model.host, self.model.x) = self.model.at(self.driver, from + out + home);
        let open = !self.rig.echo && self.rig.link != Link::Clean;
        let outcome = self.check(done, &format!("flick and back {moves:?} {hand:?}"), !open);
        if open { outcome.and_then(|()| self.sync()) } else { outcome }
    }

    /// One stroke to anywhere, in two cases of five as a drag with a button and a key down.
    fn stroke(&mut self, from: f64) -> Result<(), String> {
        let stroke = self.stroke_from(from, 0);
        let hand = self.any_hand();
        let drag = self.dice.chance(40);
        let mut held = 0;
        let mut down = false;
        let mut done = self.perform(hand, &[stroke], |_, mock| {
            if drag && !std::mem::replace(&mut down, true) {
                held += i32::from(!mock.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down: true }));
                held += i32::from(!mock.emit(CapturedEvent::Button { button: Button::Left, down: true }));
            }
        });
        if down {
            let mock = &self.rig.hosts[self.driver].mock;
            held -= i32::from(!mock.emit(CapturedEvent::Button { button: Button::Left, down: false }));
            held -= i32::from(!mock.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_SHIFT, down: false }));
        }
        done.held = held;
        (self.model.host, self.model.x) = self.model.at(self.driver, from + stroke.dx);
        self.check(done, &format!("stroke {stroke:?} {hand:?} drag {drag}"), true)
    }

    /// Slanted, over whatever borders are on the way.
    fn slanted(&mut self, from: f64) -> Result<(), String> {
        let mut stroke = self.stroke_from(from, 0);
        stroke.dy = self.dice.within(-30.0, 30.0).round();
        let hand = self.any_hand();
        let what = format!("slanted {stroke:?} {hand:?}");
        let before = self.model.y;
        let done = self.perform(hand, &[stroke], |_, _| {});
        let speeds = (0..self.rig.hosts.len()).map(|h| self.model.speed(h, self.driver));
        let (least, most) = speeds.fold((f64::MAX, 0.0_f64), |(a, b), s| (a.min(s), b.max(s)));
        (self.model.host, self.model.x) = self.model.at(self.driver, from + stroke.dx);
        let (_, _, y) = self.settle()?;
        self.model.y = y;
        let open = self.lossy && done.crossings > 0;
        self.check(done, &what, true)?;
        if open {
            return Ok(());
        }
        let moved = (y - before) * if stroke.dy < 0.0 { -1.0 } else { 1.0 };
        if moved < stroke.dy.abs() * least - EXACT || moved > stroke.dy.abs() * most + EXACT {
            return Err(format!("{what}: height {before:.2} to {y:.2}"));
        }
        Ok(())
    }

    /// The settings of a computer change while the hand is moving: the end is somewhere between
    /// what the slowest and the fastest of them make of the travel.
    fn change_while_moving(&mut self, from: f64) -> Result<(), String> {
        let hosts = self.rig.hosts.len();
        let stroke = Move { ms: 160, ..self.stroke_from(from, 0) };
        let host = self.dice.below(hosts);
        let feel = self.any_feel(host);
        let when = self.dice.below(18);
        let hand = self.any_hand();
        let wide = |m: &Model| m.host as f64 * (W - 1.0) + m.x;
        let before = wide(&self.model);
        let driver = self.driver;
        let speeds = |m: &Model| (0..hosts).map(|h| m.speed(h, driver)).collect::<Vec<_>>();
        let mut all = speeds(&self.model);
        let engine = &self.rig.hosts[host].engine;
        let mut options = engine.snapshot().options;
        options.feel = feel;
        let mut options = Some(options);
        let done = self.perform(hand, &[stroke], |number, _| {
            if number >= when {
                if let Some(options) = options.take() {
                    engine.set_options(options);
                }
            }
        });
        if let Some(options) = options.take() {
            engine.set_options(options);
        }
        self.model.feel[host] = feel;
        all.extend(speeds(&self.model));
        let what = format!("computer {host} set to {feel:?} at report {when} of {stroke:?} {hand:?}");
        // What a lossy link lost right before a crossing is not made good (see `check`).
        let open = self.lossy && done.crossings > 0;
        self.check(done, &what, false)?;
        self.sync()?;
        if open {
            return Ok(());
        }
        let (least, most) = all.iter().fold((f64::MAX, 0.0_f64), |(a, b), s| (a.min(*s), b.max(*s)));
        let end = hosts as f64 * (W - 1.0);
        let (one, two) = (before + stroke.dx * least, before + stroke.dx * most);
        let (low, high) = (one.min(two).clamp(0.0, end), one.max(two).clamp(0.0, end));
        let now = wide(&self.model);
        if now < low - EXACT || now > high + EXACT {
            return Err(format!("{what}: from {before:.1} to {now:.1}, not within {low:.1} to {high:.1}"));
        }
        Ok(())
    }

    /// Wheel and touchpad on the computer that has the cursor.
    fn wheel(&mut self) -> Result<(), String> {
        let done = self.perform(Hand::Mouse125, &[], |_, _| {});
        let mut sent = Vec::new();
        for _ in 0..1 + self.dice.below(30) {
            let pad = self.dice.chance(50);
            let mut amount = || {
                if pad {
                    self.dice.within(-80.0, 80.0) as f32
                } else {
                    self.dice.pick(&[-120.0, 120.0, 15.0, -30.0, 0.0])
                }
            };
            let (dx, dy) = (amount(), amount());
            let device = if pad { PointerDevice::Trackpad } else { PointerDevice::Mouse };
            let phase = if pad { ScrollPhase::Changed } else { ScrollPhase::None };
            let ev = ScrollEvent { dx, dy, precise: pad, device, phase, momentum: MomentumPhase::None };
            let taken = self.rig.hosts[self.driver].mock.emit(CapturedEvent::Scroll(ev));
            if taken == (self.driver == self.model.host) {
                return Err(format!("a scroll on computer {} was taken: {taken}", self.model.host));
            }
            if taken {
                sent.push(self.model.feel[self.model.host].scroll(ev));
            }
        }
        let scrolled = |h: &Host| {
            let events = h.mock.injected();
            events
                .iter()
                .filter_map(|e| if let InjectedEvent::Scroll(ev) = e { Some(*ev) } else { None })
                .collect::<Vec<_>>()
        };
        let there = &self.rig.hosts[self.model.host];
        wait_until(Duration::from_secs(2), || scrolled(there).len() >= sent.len());
        self.settle()?;
        for (i, h) in self.rig.hosts.iter().enumerate() {
            let got = scrolled(h);
            let want = if i == self.model.host { &sent[..] } else { &[] };
            if got != want {
                return Err(format!("scrolling: computer {i} got {got:?}, expected {want:?}"));
            }
        }
        self.check(done, "scrolling", true)
    }

    /// "Stay here": the borders of this computer are walls at every speed.
    fn pinned(&mut self) -> Result<(), String> {
        let host = self.model.host;
        if self.rig.old.contains(&host) {
            return Ok(());
        }
        self.rig.pin(host, true)?;
        let right = self.dice.chance(50);
        let dx = if right { 8_000.0 } else { -8_000.0 };
        let hand = self.any_hand();
        let done = self.perform(hand, &[Move { dx, dy: 0.0, ms: 160, pause: 0 }], |_, _| {});
        self.model.x = if right { W - 1.0 } else { 0.0 };
        let outcome = self.check(Done { crossings: 0, ..done }, &format!("pinned {dx} {hand:?}"), true);
        self.rig.pin(host, false)?;
        outcome
    }

    /// Ctrl+Alt+Shift+Esc in the middle of a drag.
    fn emergency(&mut self, from: f64) -> Result<(), String> {
        const CHORD: [u16; 4] = [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT, hid::KEY_ESCAPE];
        let stroke = self.stroke_from(from, 0);
        let mock = self.rig.hosts[self.driver].mock.clone();
        let mut down = false;
        self.perform(Hand::Mouse125, &[stroke], |_, mock| {
            if !std::mem::replace(&mut down, true) {
                mock.emit(CapturedEvent::Button { button: Button::Left, down: true });
                mock.emit(CapturedEvent::Key { usage: hid::KEY_A, down: true });
            }
        });
        for usage in CHORD {
            mock.emit(CapturedEvent::Key { usage, down: true });
        }
        let free = !mock.is_grabbed();
        for usage in CHORD {
            mock.emit(CapturedEvent::Key { usage, down: false });
        }
        mock.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false });
        mock.emit(CapturedEvent::Button { button: Button::Left, down: false });
        if !free {
            return Err("the emergency keys did not free the computer they were pressed on".into());
        }
        let (host, ..) = self.settle()?;
        if host != self.driver {
            return Err(format!("after the emergency keys the cursor is on {host}, not on {}", self.driver));
        }
        self.nothing_held("after the emergency keys")?;
        self.unite();
        self.sync()
    }

    /// The own hand of `host` takes its cursor unhurriedly over the nearest border.
    fn across(&self, host: usize) {
        let mock = &self.rig.hosts[host].mock;
        let dx = if host == 0 { 30.0 } else { -30.0 };
        for _ in 0..80 {
            if mock.is_grabbed() {
                return;
            }
            mock.hid(dx, 0.0);
            pace(Instant::now() + Duration::from_millis(4));
        }
    }

    /// A computer that lost the others, or was freed with the emergency keys, keeps its cursor
    /// until its own hand takes it over a border. Bring all of them back to one cursor.
    fn unite(&self) -> bool {
        // Every computer that shows one: also the one that happens to be right, because it
        // keeps its own cursor from then on, whoever comes or goes.
        for _ in 0..2 {
            for host in 0..self.rig.hosts.len() {
                if !self.rig.hosts[host].mock.is_grabbed() {
                    self.across(host);
                    let _ = self.rig.settle();
                }
            }
        }
        // The next hand may be another one.
        self.change_hands();
        self.rig.settle().is_ok()
    }

    /// Nothing is down on a computer that the hand is not at. A computer may find out later than
    /// the others that a connection is gone; how long it held on is printed and counted.
    fn nothing_held(&mut self, what: &str) -> Result<(), String> {
        let held = || {
            let mut down = std::collections::HashSet::new();
            for (i, h) in self.rig.hosts.iter().enumerate().filter(|(i, _)| *i != self.driver) {
                for event in h.mock.injected() {
                    let (name, pressed) = match event {
                        InjectedEvent::Key { usage, down } => (format!("computer {i} key {usage:#x}"), down),
                        InjectedEvent::Button { button, down } => (format!("computer {i} {button:?}"), down),
                        _ => continue,
                    };
                    if pressed {
                        down.insert(name);
                    } else {
                        down.remove(&name);
                    }
                }
            }
            down
        };
        let first = held();
        if first.is_empty() {
            return Ok(());
        }
        let since = Instant::now();
        let released = wait_until(Duration::from_secs(10), || held().is_empty());
        eprintln!("feel bench, held: {what}: {first:?}, released {released} after {:?}", since.elapsed());
        if std::env::var_os("SEAM_FEEL_TRACE").is_some() {
            for (i, h) in self.rig.hosts.iter().enumerate() {
                for (at, event) in h.mock.injected_since(0) {
                    eprintln!("  {:8.1} ms ago, computer {i} {event:?}", at.elapsed().as_secs_f64() * 1_000.0);
                }
            }
        }
        if !released {
            return Err(format!("{what}: left held: {first:?}"));
        }
        self.tally.held_late += 1;
        Ok(())
    }

    /// The connection between two computers is cut during a drag and comes back.
    fn link_loss(&mut self, from: f64) -> Result<(), String> {
        let hosts = self.rig.hosts.len();
        let a = self.dice.below(hosts);
        let b = (a + 1 + self.dice.below(hosts - 1)) % hosts;
        let stroke = Move { ms: 160, ..self.stroke_from(from, 0) };
        let when = self.dice.below(18);
        let lost = self.rig.hosts[b].id;
        let engine = &self.rig.hosts[a].engine;
        let mut cut = false;
        self.perform(Hand::Mouse125, &[stroke], |number, mock| {
            if number == 0 {
                mock.emit(CapturedEvent::Button { button: Button::Left, down: true });
            }
            if number >= when && !std::mem::replace(&mut cut, true) {
                engine.drop_test_link(lost);
            }
        });
        self.rig.hosts[self.driver].mock.emit(CapturedEvent::Button { button: Button::Left, down: false });
        let what = format!("link {a}-{b} cut at report {when} of {stroke:?}");
        // The test hook cuts for good; the computers find each other again as they would.
        let address = self.rig.hosts[b].engine.listen_addr().unwrap().to_string();
        std::thread::sleep(Duration::from_millis(100));
        self.rig.hosts[a].engine.connect_manual(&address).map_err(|e| format!("{what}: {e}"))?;
        let all_online = || {
            self.rig.hosts.iter().all(|h| h.engine.snapshot().peers.iter().filter(|p| p.online).count() == hosts - 1)
        };
        if !(wait_until(Duration::from_secs(20), all_online) && self.unite()) {
            let online: Vec<_> = self
                .rig
                .hosts
                .iter()
                .map(|h| h.engine.snapshot().peers.iter().filter(|p| p.online).count())
                .collect();
            return Err(format!("{what}: not together again: online {online:?}, {:?}", self.rig.settle()));
        }
        self.nothing_held(&what)?;
        self.sync()
    }

    fn run(&mut self, steps: usize) -> Vec<String> {
        let mut failures = Vec::new();
        if let Err(e) = self.sync() {
            return vec![e];
        }
        for number in 0..steps {
            self.tally.steps += 1;
            let Err(what) = self.step() else { continue };
            if self.rig.raced.get() {
                self.tally.raced += 1;
            } else {
                failures.push(format!("step {number} [{}; {}]: {what}", self.describe(), self.log));
            }
            // What a failed step left behind must not colour the next one.
            for host in &self.rig.hosts {
                if host.engine.snapshot().stay.is_some_and(|s| s.host == host.id) {
                    let _ = host.engine.set_stay(false);
                }
            }
            if !self.unite() || self.sync().is_err() {
                failures.push(format!("step {number}: no recovery"));
                break;
            }
        }
        failures
    }
}

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// One sequence. The failures name the seed.
fn sequence(seed: u64, steps: usize, normal: bool) -> (Tally, Vec<String>) {
    let mut play = Play::start(seed, normal);
    let failures = play.run(steps);
    let tally = play.tally;
    play.rig.stop();
    (tally, failures.into_iter().map(|f| format!("seed {seed}, {f}")).collect())
}

#[test]
fn random_hands_on_computers_of_different_speeds() {
    let many = env("SEAM_FEEL_STRESS");
    let count = many.unwrap_or(4);
    let first = env("SEAM_FEEL_SEED").unwrap_or(1);
    let steps = env("SEAM_FEEL_STEPS").unwrap_or(if many.is_some() { 40 } else { 16 }) as usize;
    let jobs = env("SEAM_FEEL_JOBS").unwrap_or(2).max(1);
    let normal = env("SEAM_FEEL_NORMAL") == Some(1);
    let next = AtomicU64::new(first);
    let total = Mutex::new((Tally::default(), Vec::new()));
    std::thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| loop {
                let seed = next.fetch_add(1, Ordering::Relaxed);
                if seed >= first + count {
                    return;
                }
                let (mut tally, mut failures) = sequence(seed, steps, normal);
                for failure in &failures {
                    eprintln!("feel bench, failed once: {failure}");
                }
                if many.is_none() && !failures.is_empty() {
                    // Real threads and sockets: in the ordinary test run only what repeats counts.
                    (tally, failures) = sequence(seed, steps, normal);
                }
                let mut total = total.lock().unwrap();
                total.0.sequences += tally.sequences;
                total.0.steps += tally.steps;
                total.0.crossings += tally.crossings;
                total.0.raced += tally.raced;
                total.0.rushed += tally.rushed;
                total.0.rushed_off += tally.rushed_off;
                total.0.held_late += tally.held_late;
                total.1.extend(failures);
                if many.is_some() && total.0.sequences % 20 == 0 {
                    eprintln!("feel bench: {:?}, {} failed", total.0, total.1.len());
                }
            });
        }
    });
    let (tally, failures) = total.into_inner().unwrap();
    println!(
        "feel bench, seeds {first} to {}, speeds {}: {tally:?}, {} failed",
        first + count - 1,
        if normal { "all 100 %" } else { "random" },
        failures.len()
    );
    report(failures);
}

/// The speed of this computer is for other computers' mice. Its own hand must not feel it, also
/// not while its travel comes back from the computer it has just left.
#[test]
fn the_own_hand_coming_home_keeps_its_own_speed() {
    for (link, old) in [
        (Link::Clean, &[][..]),
        (Link::Delayed(30), &[]),
        // A computer without the hand-off echo returns the travel in its motion stream.
        (Link::Clean, &[1]),
        (Link::Delayed(30), &[1]),
    ] {
        let rig = Rig::start_with(&[MAC, WIN], true, link, old);
        let mut options = rig.hosts[0].engine.snapshot().options;
        options.feel.pointer_speed = Speed::new(300.0);
        rig.hosts[0].engine.set_options(options);
        let mut checked = 0;
        for round in 0..6 {
            rig.go_to(0, 1, 120.5, 450.5).unwrap();
            let mock = &rig.hosts[0].mock;
            for h in &rig.hosts {
                h.mock.clear_injected();
            }
            let start = Instant::now();
            let mut reported = Vec::new();
            for k in 0..10 {
                pace(start + Duration::from_millis(8) * k);
                let went = Instant::now();
                mock.hid(-60.0, 0.0);
                reported.push((went, Instant::now()));
            }
            let (host, x, _) = rig.settle().unwrap();
            if report_in_handover(&reported, &mock.injected_since(0)) {
                continue;
            }
            checked += 1;
            let want = W - 1.0 + 120.5 - 600.0;
            assert!(
                host == 0 && (x - want).abs() < EXACT,
                "{link:?}, old {old:?}, round {round}: on {host} at {x}, expected 0 at {want}"
            );
        }
        assert!(checked > 0, "{link:?}, old {old:?}: every round met a hand-over");
        rig.stop();
    }
}
