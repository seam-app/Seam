//! The focus cue on real engines: three computers on loopback whose screens only write down what
//! they were asked to show. What a cue looks like and how it fades is tested in `seam_core::cue`;
//! here it is who shows one, when, where, and that the input never waits for it.
//!
//! Simulated: no window is opened and no real cursor or keyboard is touched.

use seam_core::cue::{CueIcon, CuePlace, CueSubject};
use seam_core::layout::Edge;

use super::*;
use crate::mock::{MockCueMode, MockCueScreen, ShownCue};

/// Longer than any arrival cue, with room for a busy machine.
const OVER: Duration = Duration::from_secs(4);

impl Trio {
    fn cue_option(&self, i: usize, on: bool) {
        let mut options = self.engine[i].snapshot().options;
        options.focus_cue = on;
        self.engine[i].set_options(options);
    }

    fn with_cues() -> Self {
        let trio = Self::new(true);
        (0..3).for_each(|i| trio.cue_option(i, true));
        trio
    }

    fn screen(&self, i: usize) -> MockCueScreen {
        self.mock[i].cue_screen()
    }

    /// Wait for cue number `n` (from zero) on computer `i`.
    fn cue_no(&self, i: usize, n: usize) -> ShownCue {
        assert!(wait_until(WAIT, || self.screen(i).cues().len() > n), "cue {n} on {i}: {:?}", self.screen(i).cues());
        self.screen(i).cues()[n].clone()
    }

    fn wait_dark(&self) {
        assert!(wait_until(OVER, || (0..3).all(|i| self.screen(i).live().is_none())), "every cue ends by itself");
    }

    fn cross_right(&self, from: usize) {
        let to = self.id[from + 1];
        assert!(wait_until(WAIT, || {
            self.push_right(from);
            self.active()[from] == to
        }));
    }
}

fn texts(cues: &[ShownCue]) -> Vec<String> {
    cues.iter()
        .filter_map(|c| match &c.subject {
            CueSubject::Notice { text, .. } => Some(text.clone()),
            CueSubject::Arrival(_) => None,
        })
        .collect()
}

#[test]
fn the_option_is_off_by_default_and_then_nothing_exists() {
    assert!(!crate::config::Options::default().focus_cue);
    let old: crate::config::Options = serde_json::from_str("{}").unwrap();
    assert!(!old.focus_cue, "a config of an older Seam");
    let mut t = Trio::new(true);
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    t.hotkey(0, hid::KEY_7);
    t.hotkey(0, hid::KEY_1);
    t.wait_active(0);
    std::thread::sleep(Duration::from_millis(200));
    for i in 0..3 {
        assert_eq!(t.screen(i).asked_for(), 0);
        assert!(t.screen(i).cues().is_empty());
    }
    // It belongs to one computer: turning it on there changes nothing on the others.
    t.cue_option(1, true);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!t.engine[0].snapshot().options.focus_cue && !t.engine[2].snapshot().options.focus_cue);
    assert!(t.screen(1).cues().is_empty(), "turning it on shows nothing");
}

#[test]
fn the_computer_the_cursor_arrives_on_shows_where_and_no_other_does() {
    let mut t = Trio::with_cues();
    // A jump: around the place the cursor lands.
    let (_, x, y) = t.mock[1].cursor_pos();
    t.hotkey(0, hid::KEY_2);
    let cue = t.cue_no(1, 0);
    assert_eq!((cue.display_id, cue.subject), (2, CueSubject::Arrival(CuePlace::Point { x, y })));
    t.wait_active(1);
    t.wait_dark();
    let cue = t.cue_no(1, 0);
    let life = cue.ended.unwrap() - cue.begun;
    assert!(cue.drawn >= 3 && cue.brightest > 0.5, "{cue:?}");
    assert!(life >= Duration::from_millis(600) && life < Duration::from_secs(2), "{life:?}");
    assert!(t.screen(0).cues().is_empty() && t.screen(2).cues().is_empty());

    // Home again by a jump.
    let (_, x, y) = t.mock[0].cursor_pos();
    t.hotkey(0, hid::KEY_1);
    assert_eq!(t.cue_no(0, 0).subject, CueSubject::Arrival(CuePlace::Point { x, y }));
    t.wait_active(0);
    std::thread::sleep(Duration::from_millis(350));

    // Through the edge to the right: a glow on computer 2's left edge, where it came in.
    t.cross_right(0);
    t.wait_active(1);
    let cue = t.cue_no(1, 1);
    let CueSubject::Arrival(CuePlace::Edge { edge: Edge::Left, at }) = cue.subject else { panic!("{cue:?}") };
    assert!((at - 300.0).abs() < 2.0, "{at}");
    std::thread::sleep(Duration::from_millis(350));

    // And back, pushed by computer 1's mouse: a glow on its right edge.
    assert!(wait_until(WAIT, || {
        t.mock[0].emit(CapturedEvent::Move { x: 400.0, y: 300.0, dx: -60.0, dy: 0.0 });
        t.active()[0] == t.id[0]
    }));
    let cue = t.cue_no(0, 1);
    assert!(matches!(cue.subject, CueSubject::Arrival(CuePlace::Edge { edge: Edge::Right, .. })), "{cue:?}");
    t.wait_dark();
    assert_eq!((0..3).map(|i| t.screen(i).cues().len()).collect::<Vec<_>>(), [2, 2, 0]);
}

#[test]
fn a_refused_key_says_why_on_the_screen_of_its_keyboard() {
    let mut t = Trio::with_cues();
    t.hotkey(0, hid::KEY_7);
    let cue = t.cue_no(0, 0);
    assert_eq!(cue.subject, CueSubject::Notice { icon: CueIcon::Refused, text: "No computer has that number".into() });

    t.mock[1].block_input(InputBlock::Display, true);
    t.mock[1].block_input(InputBlock::System, true);
    assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().any(|p| p.id == t.id[1]
        && p.input_status == seam_proto::InputAvailability::Asleep)));
    t.hotkey(0, hid::KEY_2);
    t.cue_no(0, 1);
    assert!(!t.mock[0].emit(CapturedEvent::Button { button: Button::Left, down: true }));
    t.hotkey(0, hid::KEY_3);
    t.mock[0].emit(CapturedEvent::Button { button: Button::Left, down: false });
    t.cue_no(0, 2);
    t.engine[2].shutdown();
    assert!(wait_until(WAIT, || t.engine[0].snapshot().peers.iter().any(|p| p.id == t.id[2] && !p.online)));
    t.hotkey(0, hid::KEY_3);
    t.cue_no(0, 3);
    assert_eq!(
        texts(&t.screen(0).cues()),
        ["No computer has that number", "computer 2 is asleep", "Release the mouse button first", "computer 3 is not connected"]
    );
    assert!(t.screen(1).cues().is_empty(), "only where the keys were pressed");
    t.wait_dark();
}

#[test]
fn the_stay_key_answers_once_the_pin_is_really_there() {
    let mut t = Trio::with_cues();
    t.hotkey(0, hid::KEY_0);
    t.cue_no(0, 0);
    t.hotkey(0, hid::KEY_0);
    assert!(wait_until(WAIT, || t.screen(0).cues().last().is_some_and(|c| c.subject
        == CueSubject::Notice { icon: CueIcon::Free, text: "The pointer can cross again".into() })));
    assert_eq!(texts(&t.screen(0).cues()).first().map(String::as_str), Some("The pointer stays on computer 1"));

    // Pinned on computer 2 from computer 1's keyboard: computer 1 says so.
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    let before = t.screen(0).cues().len();
    t.hotkey(0, hid::KEY_0);
    t.wait_stay(Some(1), &[0, 1, 2]);
    let cue = t.cue_no(0, before);
    assert_eq!(cue.subject, CueSubject::Notice { icon: CueIcon::Pinned, text: "The pointer stays on computer 2".into() });
    assert!(texts(&t.screen(1).cues()).is_empty());

    // The pin ends by itself with the next jump. Nobody asked, so nothing is said.
    t.hotkey(0, hid::KEY_1);
    t.wait_active(0);
    t.wait_stay(None, &[0, 1, 2]);
    t.wait_dark();
    assert_eq!(texts(&t.screen(0).cues()).len(), 3);
    // From the tray the answer is the tray's own tick.
    t.engine[0].set_stay(true).unwrap();
    t.wait_stay(Some(0), &[0, 1, 2]);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(texts(&t.screen(0).cues()).len(), 3);
}

#[test]
fn unplugging_locking_and_turning_off_end_the_cue_at_once() {
    // A message lasts long enough to be interrupted on a busy machine.
    let mut t = Trio::with_cues();
    let mut n = 0;
    let mut show = |t: &mut Trio| {
        t.hotkey(0, hid::KEY_7);
        let cue = t.cue_no(0, n);
        n += 1;
        cue
    };
    let ended_early = |t: &Trio, n: usize| {
        assert!(wait_until(WAIT, || t.screen(0).live().is_none()));
        let cue = t.screen(0).cues()[n].clone();
        let life = cue.ended.unwrap() - cue.begun;
        assert!(life < Duration::from_millis(1500), "{life:?}");
    };
    assert_eq!(show(&mut t).display_id, 1);
    t.mock[0].set_displays(vec![display(9, 1024, 768)]);
    ended_early(&t, 0);
    assert_eq!(show(&mut t).display_id, 9, "the next one is on the display that is there");
    t.mock[0].block_input(InputBlock::Display, true);
    ended_early(&t, 1);
    // The engine takes sleep and wake from a queue, and a wake forgets which modifiers are down:
    // press the next key only when the others have heard of it.
    let seen = |t: &Trio, status| {
        wait_until(WAIT, || t.engine[1].snapshot().peers.iter().any(|p| p.id == t.id[0] && p.input_status == status))
    };
    assert!(seen(&t, seam_proto::InputAvailability::Asleep));
    t.mock[0].block_input(InputBlock::Display, false);
    assert!(seen(&t, seam_proto::InputAvailability::Available));
    show(&mut t);
    t.cue_option(0, false);
    ended_early(&t, 2);
    t.hotkey(0, hid::KEY_7);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(t.screen(0).cues().len(), 3);
    // On again, and Seam ends while one is shown.
    t.cue_option(0, true);
    show(&mut t);
    t.engine[0].shutdown();
    assert!(t.screen(0).live().is_none(), "shutdown takes the window down before it returns");
}

#[test]
fn a_cursor_that_comes_home_by_itself_is_shown_where_the_system_has_it() {
    let mut t = Trio::with_cues();
    t.hotkey(0, hid::KEY_2);
    t.wait_active(1);
    t.screen(0).set_cursor(Some((1, 123.0, 45.0)));
    t.engine[1].shutdown();
    t.wait_cursor_home();
    let cue = t.cue_no(0, 0);
    assert!(matches!(cue.subject, CueSubject::Arrival(CuePlace::Point { .. })), "{cue:?}");
    t.wait_dark();
    assert_eq!(t.screen(0).cues().len(), 1);
}

impl Trio {
    fn wait_cursor_home(&self) {
        assert!(wait_until(WAIT, || self.engine[0].snapshot().active_host == self.id[0] && !self.mock[0].is_grabbed()));
    }
}

#[test]
fn a_screen_that_fails_hangs_or_panics_changes_nothing_for_the_input() {
    // If any input waited for a drawing call, it would wait this long.
    let hang = Duration::from_secs(3);
    for mode in [MockCueMode::Absent, MockCueMode::NoWindow, MockCueMode::Slow(hang), MockCueMode::Panics, MockCueMode::PlaysItself] {
        let mut t = Trio::with_cues();
        (0..3).for_each(|i| t.screen(i).set_mode(mode));
        let started = Instant::now();
        for _ in 0..3 {
            for (key, host) in [(hid::KEY_2, 1), (hid::KEY_3, 2), (hid::KEY_1, 0)] {
                let pressed = Instant::now();
                t.hotkey(0, key);
                assert!(pressed.elapsed() < hang / 2, "{mode:?}: {:?}", pressed.elapsed());
                t.wait_active(host);
                assert!(pressed.elapsed() < hang, "{mode:?}: the cursor arrived after {:?}", pressed.elapsed());
            }
            t.hotkey(0, hid::KEY_7);
        }
        t.hotkey(0, hid::KEY_2);
        t.wait_active(1);
        assert!(t.key(0, hid::KEY_A, true) && t.key(0, hid::KEY_A, false));
        assert!(t.mock[1].wait_for_injected(WAIT, |e| e.contains(&InjectedEvent::Key { usage: hid::KEY_A, down: false })));
        println!("{mode:?}: {:?}", started.elapsed());
        match mode {
            MockCueMode::PlaysItself => {
                assert!(t.screen(1).cues().iter().all(|c| c.drawn == 0) && !t.screen(1).cues().is_empty());
                t.wait_dark();
            }
            MockCueMode::Slow(_) => {}
            _ => assert!((0..3).all(|i| t.screen(i).cues().is_empty())),
        }
        if mode == MockCueMode::Absent {
            // The cue's thread asks on its own time, which can come after the keys.
            assert!(wait_until(WAIT, || t.screen(1).asked_for() > 0));
            assert_eq!(t.screen(1).asked_for(), 1, "it is not asked again and again");
        }
        // Only the cue's part: the rest of a shutdown joins low-priority threads, which a busy
        // machine can keep waiting for seconds.
        let stopping = Instant::now();
        t.engine[0].stop_focus_cue();
        assert!(stopping.elapsed() < hang, "{mode:?}: the cue holds a shutdown only a moment");
        t.engine[0].shutdown();
    }
}

/// Small and seeded; `SEAM_STRESS_SEED` repeats a run.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// Crossings, jumps, refusals, pins, sleeping screens, broken links, changing monitors and
/// options in any order and as fast as they go. `SEAM_STRESS_STEPS` makes it longer,
/// `SEAM_STRESS_BREAKS=0` leaves the connections alone.
///
/// Returns the three computers as the storm left them, awake again and with their monitors, and
/// the seed.
fn storm(cues: bool) -> (Trio, u64) {
    let number = |name: &str| std::env::var(name).ok().and_then(|v| v.parse::<u64>().ok());
    let seed = number("SEAM_STRESS_SEED").unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1
    });
    let steps = number("SEAM_STRESS_STEPS").unwrap_or(1500);
    let breaks_links = number("SEAM_STRESS_BREAKS") != Some(0);
    println!("SEAM_STRESS_SEED={seed} SEAM_STRESS_STEPS={steps}");
    let mut rng = Rng(seed);
    let mut t = if cues { Trio::with_cues() } else { Trio::new(true) };
    let (mut worst, mut emits) = (Duration::ZERO, 0u32);
    let mut asleep = [false; 3];
    let mut broken: Option<(usize, usize)> = None;
    let (mut moves, mut breaks) = (0u32, 0u32);
    // How long each single key or mouse report was held by Seam.
    let mut held = Vec::new();
    let mut events = t.engine[0].subscribe();
    for step in 0..steps {
        let i = rng.below(3) as usize;
        let (began, mut paused) = (Instant::now(), Duration::ZERO);
        if let Some(k) = asleep.iter().position(|a| *a).filter(|_| rng.below(8) == 0) {
            asleep[k] = false;
            t.mock[k].block_input(InputBlock::Display, false);
        }
        if broken.is_some() && rng.below(12) == 0 {
            let (a, b) = broken.take().unwrap();
            let _ = t.engine[a].connect_manual(&t.engine[b].listen_addr().unwrap().to_string());
        }
        match rng.below(45) {
            0..=19 => {
                let keys = [hid::KEY_1, hid::KEY_2, hid::KEY_3, hid::KEY_RIGHT_BRACKET, hid::KEY_GRAVE, hid::KEY_7, hid::KEY_0];
                let key = keys[rng.below(7) as usize];
                // A sleeping computer's own keyboard is not heard by Seam.
                if !asleep[i] {
                    for (usage, down) in [(CTRL, true), (ALT, true), (SHIFT, true), (key, true), (key, false), (SHIFT, false), (ALT, false), (CTRL, false)] {
                        let at = Instant::now();
                        t.key(i, usage, down);
                        held.push(at.elapsed());
                    }
                }
            }
            20..=31 => {
                let dx = if rng.below(2) == 0 { 90.0 } else { -90.0 };
                for _ in 0..rng.below(14) {
                    let (_, x, y) = t.mock[i].cursor_pos();
                    let at = Instant::now();
                    t.mock[i].emit(CapturedEvent::Move { x, y, dx, dy: 0.0 });
                    held.push(at.elapsed());
                }
            }
            32 => {
                // Asleep now and then, and awake again soon.
                if asleep[i] || rng.below(3) == 0 {
                    asleep[i] = !asleep[i];
                }
                t.mock[i].block_input(InputBlock::Display, asleep[i]);
            }
            33 => {
                let (w, h) = [(800, 600), (1024, 768), (640, 400)][rng.below(3) as usize];
                let mut displays = vec![display(i as u32 + 1, w, h)];
                if rng.below(2) == 0 {
                    displays.push(DisplayInfo { local_x: -500, primary: false, scale: 1.5, ..display(20 + i as u32, 500, 900) });
                }
                t.mock[i].set_displays(displays);
            }
            34 => t.cue_option(i, cues && rng.below(3) != 0),
            35 => {
                let modes = [MockCueMode::Works, MockCueMode::NoWindow, MockCueMode::Slow(Duration::from_millis(30))];
                t.screen(i).set_mode(modes[rng.below(3) as usize]);
            }
            36 => { t.mock[i].emit(CapturedEvent::EmergencyRelease); }
            37 => { let _ = t.engine[i].set_stay(rng.below(2) == 0); }
            38 => {
                if broken.is_none() && breaks_links {
                    let other = (i + 1) % 3;
                    t.engine[i].drop_test_link(t.id[other]);
                    broken = Some((i, other));
                    breaks += 1;
                }
            }
            _ => {
                paused = Duration::from_millis(rng.below(45));
                std::thread::sleep(paused);
            }
        }
        let took = began.elapsed().saturating_sub(paused);
        if took > worst { worst = took; }
        emits += 1;
        loop {
            match events.try_recv() {
                Ok(EngineEvent::ActiveHostChanged) => moves += 1,
                Ok(_) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
        for k in 0..3 {
            let cues = t.screen(k).cues();
            let live = cues.iter().filter(|c| c.ended.is_none()).count();
            assert!(live <= 1, "seed {seed}, step {step}: {live} cues on computer {k}");
        }
    }
    let shown: usize = (0..3).map(|i| t.screen(i).cues().len()).sum();
    println!(
        "{emits} steps, the cursor changed computers {moves} times, {breaks} broken links, {shown} cues, the slowest step took {worst:?}"
    );
    held.sort();
    let at = |q: f64| held[((held.len() - 1) as f64 * q) as usize];
    println!("{} reports, held for: median {:?}, p99 {:?}, p99.9 {:?}, longest {:?}", held.len(), at(0.5), at(0.99), at(0.999), at(1.0));
    assert!(shown > 20 || !cues, "seed {seed}: the storm shows cues");
    assert!(wait_until(Duration::from_secs(6), || (0..3).all(|i| t.screen(i).live().is_none())), "seed {seed}: every cue ends");
    assert!(worst < Duration::from_secs(2), "seed {seed}: {worst:?}");

    if let Some((a, b)) = broken {
        let _ = t.engine[a].connect_manual(&t.engine[b].listen_addr().unwrap().to_string());
    }
    for i in 0..3 {
        t.mock[i].block_input(InputBlock::Display, false);
        t.mock[i].set_displays(vec![display(i as u32 + 1, 800, 600)]);
        t.screen(i).set_mode(MockCueMode::Works);
        t.cue_option(i, cues);
    }
    let settled = wait_until(WAIT, || {
        t.engine.iter().all(|e| {
            let snapshot = e.snapshot();
            snapshot.jump_order == t.id
                && snapshot.peers.iter().filter(|p| p.online && p.input_status == seam_proto::InputAvailability::Available).count() >= 2
        })
    });
    assert!(
        settled,
        "seed {seed}: all three are awake and connected\n{}",
        t.engine
            .iter()
            .map(|e| {
                let s = e.snapshot();
                let peers: Vec<_> = s.peers.iter().map(|p| (p.name.clone(), p.online, p.input_status)).collect();
                let placed: Vec<_> = s.layout.placements.iter().map(|p| (p.host.as_u128() & 15, p.display_id, p.gx, p.w)).collect();
                format!(
                    "{}\n  order {:?}, peers {peers:?}, layout {} {placed:?}",
                    e.focus_report(), s.jump_order, s.layout.version
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    );
    (t, seed)
}

#[test]
fn a_random_storm_never_piles_up_cues_or_holds_the_input() {
    let (mut t, seed) = storm(true);
    // After all that every computer still shows what it has to.
    for i in 0..3 {
        let before = t.screen(i).cues().len();
        t.hotkey(i, hid::KEY_7);
        assert!(wait_until(WAIT, || t.screen(i).cues().len() > before), "seed {seed}: a cue on {i}");
    }
    t.wait_dark();
}

/// Not about the cue, which is off here: whatever a storm did, all three computers agree where
/// the cursor is, and a jump still brings it anywhere. Before 0.8.6 one run in eight ended with a
/// cursor hidden on every computer: the one it was sent to had used its own emergency release
/// and refused it without a word. `engine::focus_sim` plays the same in steps that repeat.
#[test]
fn after_a_storm_without_cues_the_computers_agree_where_the_cursor_is() {
    let (mut t, seed) = storm(false);
    for (key, host) in [(hid::KEY_2, 1), (hid::KEY_3, 2), (hid::KEY_1, 0), (hid::KEY_2, 1)] {
        let mut events = t.engine[0].subscribe();
        let (typed, injected) = (t.typed[0].len(), t.mock.iter().map(|m| m.injected().len()).collect::<Vec<_>>());
        t.hotkey(0, key);
        // The last of the storm may still be arriving: a monitor that came back, a connection that
        // is being replaced. Seam says then that the computer is not available, and a hand presses
        // again. So it does when the last mouse travel of the storm, lost with a connection, comes
        // in with the jump key and carries the cursor over an edge. What must not happen is that
        // they disagree about the cursor, which no hand can repair.
        let mut said = Vec::new();
        let (started, mut pressed) = (Instant::now(), Instant::now());
        let agreed = loop {
            let mut refused = false;
            while let Ok(event) = events.try_recv() {
                refused |= matches!(&event, EngineEvent::Cue { code, .. } if code == "jump:unavailable");
                said.push((started.elapsed(), event));
            }
            if t.active().iter().all(|a| *a == t.id[host]) { break true; }
            if started.elapsed() > Duration::from_secs(20) { break false; }
            let active = t.active();
            let elsewhere = active.iter().all(|a| *a == active[0]) && pressed.elapsed() > Duration::from_secs(2);
            if refused || elsewhere {
                std::thread::sleep(Duration::from_millis(300));
                t.hotkey(0, key);
                pressed = Instant::now();
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(
            agreed,
            "seed {seed}: jump to computer {}: typed here {:?}, injected {:?}, said {:?}, grabbed {:?}\n{}",
            host + 1,
            &t.typed[0][typed..],
            t.mock.iter().zip(&injected).map(|(m, n)| m.injected().split_off(*n)).collect::<Vec<_>>(),
            said,
            t.mock.iter().map(MockHandle::is_grabbed).collect::<Vec<_>>(),
            t.engine.iter().map(Engine::focus_report).collect::<Vec<_>>().join("\n")
        );
    }
}

/// A measurement, not a check: what a jump costs the keyboard hook and how soon the cursor is
/// placed, with the cue off and on, taken in turns. Cues are running all the time in the "on"
/// rounds. `cargo test --release -p seam-daemon --lib cost_of_a_jump -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement; run it alone and in release"]
fn cost_of_a_jump_with_and_without_cues() {
    let mut t = Trio::new(true);
    let mut hook = [Vec::new(), Vec::new(), Vec::new()];
    let mut arrival = [Vec::new(), Vec::new(), Vec::new()];
    for round in 0..60 {
        // Off, on, and off once more as the control.
        let kind = round % 3;
        (0..3).for_each(|i| t.cue_option(i, kind == 1));
        std::thread::sleep(Duration::from_millis(50));
        for jump in 0..40 {
            let (key, host) = if jump % 2 == 0 { (hid::KEY_2, 1) } else { (hid::KEY_1, 0) };
            for modifier in [CTRL, ALT, SHIFT] { t.key(0, modifier, true); }
            let placed = t.mock[host].injected().len();
            let pressed = Instant::now();
            t.key(0, key, true);
            hook[kind].push(pressed.elapsed().as_nanos() as f64 / 1000.0);
            let at = loop {
                let new = t.mock[host].injected_since(placed);
                if let Some((at, _)) = new.iter().find(|(_, e)| matches!(e, InjectedEvent::MoveAbs { .. })) { break *at; }
                assert!(pressed.elapsed() < WAIT, "the cursor is placed");
                std::thread::sleep(Duration::from_micros(200));
            };
            arrival[kind].push((at - pressed).as_nanos() as f64 / 1000.0);
            t.key(0, key, false);
            for modifier in [SHIFT, ALT, CTRL] { t.key(0, modifier, false); }
            std::thread::sleep(Duration::from_millis(4));
        }
    }
    for (name, samples) in [("hook, us", &mut hook), ("key to cursor placed, us", &mut arrival)] {
        for (kind, label) in ["off", "on", "off again"].into_iter().enumerate() {
            let s = &mut samples[kind];
            s.sort_by(f64::total_cmp);
            let at = |q: f64| s[((s.len() - 1) as f64 * q) as usize];
            println!("{name:26} cue {label:9} n {} median {:8.1} p95 {:8.1} p99 {:8.1}", s.len(), at(0.5), at(0.95), at(0.99));
        }
    }
    println!("cues shown: {:?}", (0..3).map(|i| t.screen(i).cues().len()).collect::<Vec<_>>());
}
