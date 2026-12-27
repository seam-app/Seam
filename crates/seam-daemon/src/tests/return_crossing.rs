//! The way home, played once and never again: the hand is on a Mac, the cursor comes back from
//! Windows, and the Mac must not give it away at once.
//!
//! The crossing bench plays a scenario again when a report of the driver falls inside a
//! hand-over ([`super::report_in_handover`]). With the hand on the Mac that hand-over IS the
//! return, so a fault there is hidden. Here every play counts, one line each.
//!
//! The deterministic placement tests run by default, with no sockets. The
//! threaded measurements below use the mock's switch, independent of the
//! native Mac opt-in. Two groups use `#[ignore]` for open faults or measurements.
//!
//! 1. The bench's own model, with the time between the end of the Mac's grab and the entry
//!    placement stretched ([`MockHandle::delay_next_placement`]).
//! 2. Directed reports that the model never makes. They show what our code does IF macOS
//!    delivers such a report. They do not show that macOS does.
//!
//! Everything is simulated: no real event tap, window server, cursor or radio. The mock runs the
//! real `ParkWarpFilter`, focus session, engine, encryption and loopback sockets.

use super::*;
use crate::mock::{HandOver, LateJump};

#[path = "return_accounts.rs"]
mod accounts;

#[path = "return_placement.rs"]
mod placement;

/// The report that brings the cursor home, from half of it before the border: next to no travel
/// is left over for the Mac.
const HOME_STEP: f64 = 0.5;
const ENTRY_X: f64 = 1439.0;
const ROW_Y: f64 = 450.0;
/// The centre of the Mac's second display, where its cursor is parked.
const PARK_X: f64 = 720.0;
const PARK_Y: f64 = 450.0;
const MAC_SECOND_LEFT: f64 = 1440.0;
/// From the park point to the entry point.
const JUMP: f64 = ENTRY_X - PARK_X;

/// One line of the table that `scripts/return-bench.sh` prints.
/// `ends`: whether a play failed, and where its cursor ended.
fn bench(
    cell: &str,
    plays: usize,
    failed: usize,
    wrong_place: Option<usize>,
    ends: &[(bool, String)],
    order_forced: bool,
) {
    println!(
        "bench | {cell} | {plays} | {failed} | {} | {} | {}",
        wrong_place.map_or("-".into(), |n| n.to_string()),
        landing(ends),
        if order_forced { "order forced" } else { "wall-clock" }
    );
}

/// Where the cursors of the failed plays ended, or those of all plays if none failed: the two
/// most frequent places.
fn landing(ends: &[(bool, String)]) -> String {
    let any_failed = ends.iter().any(|(failed, _)| *failed);
    let mut places = std::collections::BTreeMap::<&str, usize>::new();
    for (_, end) in ends.iter().filter(|(failed, _)| *failed == any_failed) {
        *places.entry(end).or_default() += 1;
    }
    let mut places: Vec<_> = places.into_iter().collect();
    places.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    let more = places.len().saturating_sub(2);
    let shown: Vec<&str> = places.iter().take(2).map(|(end, _)| *end).collect();
    match (shown.is_empty(), more) {
        (true, _) => "-".into(),
        (_, 0) => shown.join("; "),
        _ => format!("{}; {more} other places", shown.join("; ")),
    }
}

/// `SEAM_RETURN_FULL=1` (what `scripts/return-bench.sh` sets) plays the long series.
fn full_series() -> bool {
    std::env::var("SEAM_RETURN_FULL").is_ok_and(|v| v == "1")
}

// ---- Part 1: the unchanged model with a stretched hand-over ----

const DELAYS_MS: [u64; 7] = [0, 1, 2, 4, 6, 10, 20];

/// One play, as the Mac's record of grabs, placements and reports tells it.
#[derive(Default)]
struct WayHome {
    /// From the end of the grab to the entry placement.
    realised_us: Option<i64>,
    /// From the entry placement to the new grab. Negative: given away before the placement.
    kept_us: Option<i64>,
    gave_away: bool,
    /// Hand reports from the end of the grab, and from the placement, to the new grab.
    reports_since_release: usize,
    reports_since_placement: usize,
    /// When the reports from the end of the grab on came, up to the new grab or thirty.
    reports_us: Vec<i64>,
    /// How many of them came before the placement.
    before_placement: usize,
}

fn micros(from: Instant, to: Instant) -> i64 {
    match to.checked_duration_since(from) {
        Some(d) => d.as_micros() as i64,
        None => -((from - to).as_micros() as i64),
    }
}

fn way_home(log: &[(Instant, HandOver)]) -> WayHome {
    let mut home = WayHome::default();
    let find = |from: usize, what: HandOver| {
        log[from..].iter().position(|(_, w)| *w == what).map(|i| i + from)
    };
    let Some(out) = find(0, HandOver::Grabbed) else { return home };
    let Some(released) = find(out, HandOver::Released) else { return home };
    let placed = find(released, HandOver::Placed);
    let again = find(released, HandOver::Grabbed);
    home.realised_us = placed.map(|p| micros(log[released].0, log[p].0));
    let is_hand = |(_, w): &&(Instant, HandOver)| *w == HandOver::Hand;
    home.reports_us = log[released..again.unwrap_or(log.len())]
        .iter()
        .filter(is_hand)
        .take(30)
        .map(|(at, _)| micros(log[released].0, *at))
        .collect();
    home.before_placement = log[released..placed.unwrap_or(log.len())].iter().filter(is_hand).count();
    if let Some(again) = again {
        let hands = |from: usize| {
            log.get(from..again).map_or(0, |l| l.iter().filter(|(_, w)| *w == HandOver::Hand).count())
        };
        home.gave_away = true;
        home.kept_us = placed.map(|p| micros(log[p].0, log[again].0));
        home.reports_since_release = hands(released);
        home.reports_since_placement = placed.map_or(0, hands);
    }
    home
}

#[test]
fn the_way_home_is_read_from_the_record() {
    use HandOver::*;
    let t0 = Instant::now();
    let at = |us: u64, what| (t0 + Duration::from_micros(us), what);
    let kept = [at(0, Hand), at(1, Grabbed), at(5, Hand), at(9, Released), at(13, Placed), at(20, Hand)];
    let home = way_home(&kept);
    assert!(!home.gave_away);
    assert_eq!((home.realised_us, home.kept_us), (Some(4), None));
    let mut lost = kept.to_vec();
    lost.extend([at(30, Hand), at(31, Grabbed), at(40, Hand)]);
    let home = way_home(&lost);
    assert!(home.gave_away);
    assert_eq!(home.kept_us, Some(18));
    assert_eq!((home.reports_since_release, home.reports_since_placement), (2, 2));
    let early = [at(1, Grabbed), at(9, Released), at(10, Hand), at(11, Grabbed), at(13, Placed)];
    let home = way_home(&early);
    assert_eq!((home.kept_us, home.reports_since_release, home.reports_since_placement), (Some(-2), 1, 0));
}

/// Median and maximum, or dashes.
fn spread(mut values: Vec<i64>) -> String {
    values.sort_unstable();
    match (values.first(), values.last()) {
        (Some(min), Some(max)) => format!("{min}/{}/{max}", values[values.len() / 2]),
        _ => "-".into(),
    }
}

/// One play of the first part.
struct FirstTry {
    asked_ms: u64,
    hand: Hand,
    /// How far the cursor ended from where the hand put it, along the way home. Positive: short.
    short_by: Option<f64>,
    /// What the standstill repair did during the play.
    repair_steps: u64,
    home: WayHome,
    setup: bool,
    away: bool,
    place: bool,
    held: bool,
    park_only: bool,
    other: bool,
    in_hand_over: bool,
}

impl FirstTry {
    /// The placement came more than a millisecond off the asked time.
    fn missed(&self) -> bool {
        self.home.realised_us.is_some_and(|us| (us - self.asked_ms as i64 * 1000).abs() > 1000)
    }

    fn good(&self) -> bool {
        !(self.setup || self.away || self.place || self.held || self.park_only || self.other)
    }
}

/// The value below which `percent` of the sorted values lie.
fn percentile(values: &mut [i64], percent: usize) -> String {
    values.sort_unstable();
    values.get((values.len() * percent / 100).min(values.len().saturating_sub(1))).map_or("-".into(), i64::to_string)
}

const FIRST_TRIES_HEAD: &str = "plays | setup errors | missed the asked time by over 1 ms | realised us p5 | median | p95 | \
    a report before the placement | good | gave away again | wrong place | park only | held | other | \
    bench would repeat | placement to new grab us min/median/max | reports since release | since placement";

fn first_tries_row(plays: &[&FirstTry]) -> String {
    let count = |what: fn(&FirstTry) -> bool| plays.iter().filter(|p| what(p)).count();
    let mut realised: Vec<i64> = plays.iter().filter_map(|p| p.home.realised_us).collect();
    let away = |get: fn(&WayHome) -> Option<i64>| {
        spread(plays.iter().filter(|p| p.home.gave_away).filter_map(|p| get(&p.home)).collect())
    };
    [
        plays.len().to_string(),
        count(|p| p.setup).to_string(),
        count(FirstTry::missed).to_string(),
        percentile(&mut realised, 5),
        percentile(&mut realised, 50),
        percentile(&mut realised, 95),
        count(|p| p.home.before_placement > 0).to_string(),
        count(FirstTry::good).to_string(),
        count(|p| p.away).to_string(),
        count(|p| p.place).to_string(),
        count(|p| p.park_only).to_string(),
        count(|p| p.held).to_string(),
        count(|p| p.other).to_string(),
        count(|p| p.in_hand_over).to_string(),
        away(|h| h.kept_us),
        away(|h| Some(h.reports_since_release as i64)),
        away(|h| Some(h.reports_since_placement as i64)),
    ]
    .join(" | ")
}

/// There and back with every hand, each seed played once. Every second play holds a button and
/// a key all the way, so that "held" can fail at all. `SEAM_RETURN_PLAYS` sets the plays per
/// delay (85: 51 with the fast mouse, 17 with each other hand). `SEAM_RETURN_REPAIR=off` runs
/// the Mac without its standstill repair.
#[test]
#[ignore = "measurement of about ten minutes: first tries of the way home, no repeats"]
fn first_tries_home_to_the_mac_with_a_stretched_hand_over() {
    let plays: usize = std::env::var("SEAM_RETURN_PLAYS").ok().and_then(|n| n.parse().ok()).unwrap_or(85);
    let repair = !std::env::var("SEAM_RETURN_REPAIR").is_ok_and(|v| v == "off");
    let all = gestures();
    let free = all.iter().find(|g| g.name == "fast there and back").unwrap().clone();
    let mut dragged = free.clone();
    dragged.parts.splice(0..0, [Part::Key(true), Part::Button(true)]);
    dragged.parts.extend([Part::Button(false), Part::Key(false)]);

    let mut tries = Vec::new();
    for delay in DELAYS_MS {
        let rig = Rig::start(&[MAC, WIN], true, Link::Clean);
        let mac = &rig.hosts[0].mock;
        mac.set_mac_park_on_own_display(true);
        mac.set_standstill_repair(repair);
        for n in 0..plays {
            // Three of five plays with the main hand, the fast mouse.
            let hand = [Hand::Mouse1000, Hand::Mouse125, Hand::Mouse1000, Hand::Trackpad, Hand::Mouse1000][n % 5];
            let holds = n % 2 == 1;
            let gesture = if holds { &dragged } else { &free };
            // The same seeds for every delay.
            let seed = (n as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            let line = format!("play delay_ms={delay} n={n} seed={seed:016x} hand={hand:?} holds={}", u8::from(holds));
            let mut play = FirstTry {
                asked_ms: delay,
                hand,
                short_by: None,
                repair_steps: 0,
                home: WayHome::default(),
                setup: false,
                away: false,
                place: false,
                held: false,
                park_only: false,
                other: false,
                in_hand_over: false,
            };
            // `play` starts with the same call; done here first, so that the delay is armed
            // after any return that belongs to the setup.
            if let Err(what) = rig.go_to(0, 0, W - 1.0 - gesture.from_edge, gesture.y) {
                play.setup = true;
                tries.push(play);
                println!("{line} class=setup_error | {what}");
                continue;
            }
            mac.record_hand_overs();
            mac.delay_next_placement((delay > 0).then(|| Duration::from_millis(delay)));
            rig.dice.set(seed);
            let steps = mac.standstill_repair_steps();
            let result = rig.play(0, hand, gesture, 0, 1);
            play.repair_steps = mac.standstill_repair_steps() - steps;
            let unused = mac.placement_delay_armed();
            mac.delay_next_placement(None);
            play.home = way_home(&mac.hand_overs());
            play.in_hand_over = rig.raced.get();

            let text = result.err().unwrap_or_default();
            let park = text.contains("from its park point");
            play.away = play.home.gave_away || text.contains("focus changed");
            play.place = text.contains("cursor on computer") || text.contains("travel lost or invented");
            play.held = text.contains("buttons or keys held");
            if text.starts_with("cursor at (") {
                let number = |after: &str| -> Option<f64> {
                    text.split(after).nth(1)?.split(',').next()?.parse().ok()
                };
                play.short_by = number("cursor at (").zip(number("expected (")).map(|(is, want)| is - want);
            }
            play.park_only = park && !(play.away || play.place || play.held);
            play.other = !text.is_empty() && !(play.away || play.place || play.held || park);
            let classes: Vec<&str> = [
                (play.away, "gave_away_again"),
                (play.place, "wrong_place"),
                (play.held, "held"),
                (play.park_only, "park_only"),
                (play.other, "other"),
                (play.good(), "good"),
            ]
            .into_iter()
            .filter_map(|(yes, name)| yes.then_some(name))
            .collect();
            let number = |v: Option<i64>| v.map_or("-".into(), |v| v.to_string());
            println!(
                "{line} class={} realised_us={} missed={} before_placement={} kept_us={} reports_since_release={} \
                 reports_since_placement={} in_hand_over={} delay_unused={} repair_steps={} reports_us={:?} | {text}",
                classes.join("+"),
                number(play.home.realised_us),
                u8::from(play.missed()),
                play.home.before_placement,
                number(play.home.kept_us),
                play.home.reports_since_release,
                play.home.reports_since_placement,
                u8::from(play.in_hand_over),
                u8::from(unused),
                play.repair_steps,
                play.home.reports_us,
            );
            tries.push(play);
        }
        rig.stop();
    }
    let steps: u64 = tries.iter().map(|p| p.repair_steps).sum();
    println!("standstill repair: {}, {steps} steps in all plays", if repair { "on" } else { "off" });
    println!("table hand, asked ms | short of the hand by median | p90 | most | {FIRST_TRIES_HEAD}");
    for hand in [Hand::Mouse1000, Hand::Mouse125, Hand::Trackpad] {
        for delay in DELAYS_MS {
            let of: Vec<&FirstTry> = tries.iter().filter(|p| p.asked_ms == delay && p.hand == hand).collect();
            let mut short: Vec<i64> = of.iter().filter_map(|p| p.short_by).map(|by| by.round() as i64).collect();
            let [median, p90, most] = [50, 90, 100].map(|p| percentile(&mut short, p));
            println!("table {hand:?}, {delay} | {median} | {p90} | {most} | {}", first_tries_row(&of));
            let count = |what: fn(&FirstTry) -> bool| of.iter().filter(|p| what(p)).count();
            let given_away = count(|p| p.away || p.setup || p.held || p.other);
            let end = match given_away {
                0 => format!("Mac, {median} units short in the median"),
                _ => "see the lines of the plays".into(),
            };
            let cell = format!("plain hand-over, {hand:?}, {delay} ms");
            bench(&cell, of.len(), given_away, Some(count(|p| p.place)), &[(given_away > 0, end)], false);
        }
    }
    // The same plays by what the machine really did.
    println!("achieved from us, below us | {FIRST_TRIES_HEAD}");
    for (from, to) in [(0, 500), (500, 1500), (1500, 3000), (3000, 5000), (5000, 8000), (8000, 15_000), (15_000, i64::MAX)] {
        let of: Vec<&FirstTry> =
            tries.iter().filter(|p| p.home.realised_us.is_some_and(|us| (from..to).contains(&us))).collect();
        println!("achieved {from}, {to} | {}", first_tries_row(&of));
    }
    let of: Vec<&FirstTry> = tries.iter().filter(|p| p.home.realised_us.is_none()).collect();
    println!("achieved unknown | {}", first_tries_row(&of));
    let away = tries.iter().filter(|p| p.away).count();
    assert_eq!(away, 0, "the Mac gave the cursor away again after it had come home");
}

// ---- Part 2: directed reports ----

/// The owner's row, as far as it matters here: two 1440x900 displays of a Mac side by side and
/// a 1920x1080 Windows screen right of the second. With `third` another Windows computer of the
/// same size stands left of the Mac's main display.
fn mac_mac_windows(third: bool, link: Link) -> Rig {
    let mut second = display(2, 1440, 900);
    second.local_x = MAC_SECOND_LEFT as i32;
    second.primary = false;
    let mut sides =
        vec![(Os::MacOs, MAC, vec![display(1, 1440, 900), second]), (Os::Windows, WIN, vec![display(3, 1920, 1080)])];
    if third {
        sides.push((Os::Windows, WIN, vec![display(4, 1920, 1080)]));
    }
    let mut row = vec![(0, 1, 0, 0, 1440, 900), (0, 2, 1440, 0, 1440, 900), (1, 3, 2880, 0, 1920, 1080)];
    if third {
        row.push((2, 4, -1920, 0, 1920, 1080));
    }
    rig_of(sides, &row, link)
}

/// `SEAM_RETURN_FIX_PARTS`, or all parts.
fn fix_parts_wanted() -> u8 {
    std::env::var("SEAM_RETURN_FIX_PARTS").map_or(7, |v| v.parse().expect("parts 0 to 7"))
}

thread_local! {
    /// The parts for the rigs that this test builds from now on, if it compares versions.
    static PARTS: std::cell::Cell<Option<u8>> = const { std::cell::Cell::new(None) };
}

/// The parts of the return fix that the Mac of every bench rig runs with, one bit each:
/// Bit 1 filters the placement displacement. Bits 2 and 4 are reserved and
/// have no effect in this candidate. `SEAM_RETURN_FIX_PARTS=0` bypasses the
/// filter in the same build.
fn set_fix_parts(hosts: &[Host]) {
    let parts = PARTS.get().unwrap_or_else(fix_parts_wanted);
    for host in hosts {
        host.mock.set_return_fix_parts(parts);
        host.engine.return_fix_parts(parts);
    }
    println!("return fix, parts {parts}");
}

/// Computers and where their displays stand: computer, display, x, y, width, height.
fn rig_of(
    sides: Vec<(Os, OsPointerModel, Vec<DisplayInfo>)>,
    row: &[(usize, u32, i32, i32, u32, u32)],
    link: Link,
) -> Rig {
    let hosts: Vec<Host> = sides
        .into_iter()
        .enumerate()
        .map(|(i, (os, model, displays))| {
            let id = Uuid::from_u128(7_100 + i as u128);
            let dir = temp_config_dir(&format!("return-{i}"));
            let (mock, backend) = MockPlatform::with_os(os, displays);
            mock.set_os_pointer_model(model);
            mock.set_mac_park_on_own_display(true);
            let mut opts = loopback_start_opts(id, &format!("Return{i}"));
            opts.inbound_link = match link {
                Link::Clean => None,
                Link::Delayed(ms) => Some(LinkShape::Delayed(Duration::from_millis(ms))),
                Link::Bursts => Some(LinkShape::Bursts(Instant::now() - Duration::from_millis(300))),
                Link::MotionAhead => Some(LinkShape::MotionAhead(Instant::now() - Duration::from_millis(300))),
            };
            let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
            Host { id, mock, engine, dir }
        })
        .collect();
    set_fix_parts(&hosts);
    let code = hosts[0].engine.create_space("Bench", None).unwrap();
    for host in &hosts[1..] {
        host.engine.join_space_at(&code, None, &[hosts[0].engine.listen_addr().unwrap()]).unwrap();
    }
    if hosts.len() > 2 {
        hosts[1].engine.connect_manual(&hosts[2].engine.listen_addr().unwrap().to_string()).unwrap();
    }
    assert!(
        wait_until(Duration::from_secs(10), || hosts.iter().all(|h| {
            let snap = h.engine.snapshot();
            snap.options.combine_devices && snap.peers.iter().filter(|p| p.online).count() == hosts.len() - 1
        })),
        "the computers did not find each other"
    );
    let version = hosts[0].engine.snapshot().layout.version + 10;
    let row: Vec<Placement> = row
        .iter()
        .map(|&(host, display_id, gx, gy, w, h)| Placement { host: hosts[host].id, display_id, gx, gy, w, h })
        .collect();
    assert!(
        wait_until(Duration::from_secs(5), || hosts[0]
            .engine
            .set_layout(Layout::new(version, hosts[0].id, row.clone()))
            .is_ok()),
        "the layout was refused"
    );
    assert!(wait_until(Duration::from_secs(5), || hosts.iter().all(|h| h.engine.snapshot().layout.version > version)));
    let rig = Rig {
        hosts,
        link,
        combine: true,
        echo: true,
        old: Vec::new(),
        extra: std::cell::Cell::new(Extra::None),
        dice: std::cell::Cell::new(1),
        raced: std::cell::Cell::new(false),
    };
    rig.settle().expect("one cursor");
    rig
}

/// One report of the Mac's own device.
#[derive(Clone, Copy)]
struct Shot {
    /// Where the report says the cursor is, local to the second display. The main display is
    /// left of it, from -1440.
    x: f64,
    dx: f64,
    dy: f64,
    /// At the height of the park point, not of the entry.
    parked: bool,
    /// The cursor is there too. Not so for a report that carries an old place.
    real: bool,
    /// Milliseconds after the report before it.
    later: u64,
}

fn shot(x: f64, dx: f64) -> Shot {
    Shot { x, dx, dy: 0.0, parked: false, real: true, later: 0 }
}

/// A report located at the park point.
fn at_park(dx: f64) -> Shot {
    Shot { parked: true, real: false, ..shot(PARK_X, dx) }
}

/// A report at the entry point with the way from the park point to it on top of the hand's.
fn with_the_jump(entry_y: f64) -> Shot {
    Shot { dy: entry_y - PARK_Y, ..shot(ENTRY_X, JUMP + HAND) }
}

fn stale(x: f64, dx: f64) -> Shot {
    Shot { real: false, ..shot(x, dx) }
}

fn after(ms: u64, shot: Shot) -> Shot {
    Shot { later: ms, ..shot }
}

/// Good reports of the hand going on inwards from the entry point, before the odd one.
const ALONE: &[f64] = &[];
/// The 8 units that end the entry guard are not reached.
const NOT_CLEARED: &[f64] = &[-2.0, -2.0];
const ONE_CLEARING: &[f64] = &[-9.0];
const THREE_CLEARING: &[f64] = &[-3.0, -3.0, -3.0];

/// When the first odd report comes, after the entry placement.
const AT_MS: [u64; 6] = [0, 1, 2, 3, 7, 14];
/// The order of everything in a directed cell is forced, so one play for each time is enough.
const REPEATS: usize = 1;

/// Where the cursor comes home, and whether the hand goes on inwards after the odd reports:
/// ten reports of 3 units, a millisecond apart, through the bench's own model (which puts the
/// displacement of a new park into the first of them, if there was one).
#[derive(Clone, Copy)]
struct Scene {
    entry_y: f64,
    goes_on: bool,
}

const PLAIN: Scene = Scene { entry_y: ROW_Y, goes_on: false };

struct Played {
    kept: bool,
    /// Units the Mac sent to the Windows computers for the first odd report, and in all.
    sent_first: f64,
    sent: f64,
    /// Where the visible cursor ended.
    end: String,
    /// It stayed on the Mac, but not where the last report that moved it and the hand's own
    /// reports after that put it.
    misplaced: bool,
    /// How much later than asked the latest odd report came.
    late_us: i64,
    /// The machine was so slow that a time limit of the code (50 ms of doubt, 150 ms of guard,
    /// 40 ms of the remembered movement) may have passed meanwhile: says nothing either way.
    too_late: bool,
}

/// Wait until the travel left over from the crossing report has moved the Mac's cursor, so that
/// it cannot fall between two reports of a script. `own`: the injected events before it.
fn wait_for_the_rest(mac: &MockHandle, own: usize, units: f64) -> Result<(), String> {
    let start = Instant::now();
    loop {
        let made: f64 = mac.injected()[own..]
            .iter()
            .map(|e| if let InjectedEvent::MoveRel { dx, .. } = e { *dx } else { 0.0 })
            .sum();
        if made <= -units {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(1) {
            return Err("the travel after the grant did not come".into());
        }
        std::hint::spin_loop();
    }
}

/// Bring the cursor to a quarter of a unit from the Windows border, with every guard and hint
/// of the way there expired.
fn wait_at_the_windows_border(rig: &Rig, entry_y: f64) -> Result<(), String> {
    let mac = &rig.hosts[0].mock;
    for _ in 0..8 {
        std::thread::sleep(Duration::from_millis(200));
        let (host, x, y) = rig.settle()?;
        if host == 0 {
            mac.set_cursor_pos(2, 1400.0, entry_y);
            mac.hid(1.0, 0.0);
            mac.hid(60.0, 0.0);
        } else if host == 2 {
            // On the computer left of the Mac: over its right border.
            mac.hid(1.0, 0.0);
            mac.hid(1960.0 - x, 0.0);
        } else if (x - HOME_STEP / 2.0).abs() < 1e-6 && (y - entry_y).abs() < 1e-6 {
            return Ok(());
        } else {
            mac.hid(40.0, entry_y - y);
            let (host, x, _) = rig.settle()?;
            if host == 1 {
                mac.hid(HOME_STEP / 2.0 - x, 0.0);
            }
        }
    }
    Err("could not bring the cursor to the Windows border".into())
}

/// One return through the right edge of the Mac's second display: when it was placed. What was
/// left of the crossing report's travel has been made.
fn return_to_the_mac(rig: &Rig, entry_y: f64) -> Result<Instant, String> {
    let mac = &rig.hosts[0].mock;
    wait_at_the_windows_border(rig, entry_y)?;
    let own = mac.injected().len();
    mac.record_hand_overs();
    mac.hid(-HOME_STEP, 0.0);
    let deadline = Instant::now() + Duration::from_secs(2);
    let placed = loop {
        if let Some((at, _)) = mac.hand_overs().iter().find(|(_, w)| *w == HandOver::Placed) {
            break *at;
        }
        if Instant::now() > deadline {
            return Err("the cursor did not come home".into());
        }
        std::hint::spin_loop();
    };
    wait_for_the_rest(mac, own, 0.2)?;
    Ok(placed)
}

/// Units that arrived on the computers beside the Mac since `before`, their injected events then.
fn sent_since(others: &[Host], before: &[usize]) -> f64 {
    others
        .iter()
        .zip(before)
        .flat_map(|(h, from)| h.mock.injected()[*from..].to_vec())
        .map(|e| if let InjectedEvent::MoveRel { dx, .. } = e { dx } else { 0.0 })
        .sum()
}

/// One return ([`return_to_the_mac`]), then `lead`, then `odd`, the first of them `at_ms` after
/// the entry placement.
fn come_home(rig: &Rig, scene: Scene, lead: &[f64], odd: &[Shot], at_ms: u64) -> Result<(Played, String), String> {
    let mac = &rig.hosts[0].mock;
    let others = &rig.hosts[1..];
    let placed = return_to_the_mac(rig, scene.entry_y)?;
    let epoch = rig.hosts[0].engine.test_focus_epoch();
    let before: Vec<usize> = others.iter().map(|h| h.mock.injected().len()).collect();
    let sent = || sent_since(others, &before);
    match mac.cursor_pos() {
        (2, x, y) if (x - ENTRY_X).abs() <= 0.5 && y == scene.entry_y => {}
        at => return Err(format!("came home at {at:?}")),
    }

    let report = |s: Shot| {
        let y = if s.parked { PARK_Y } else { scene.entry_y };
        mac.mac_report(MAC_SECOND_LEFT + s.x, y, s.dx, s.dy, s.real)
    };
    let mut x = ENTRY_X;
    for (i, dx) in lead.iter().enumerate() {
        pace(placed + Duration::from_micros(at_ms * 1000 * i as u64 / lead.len() as u64));
        x += dx;
        report(shot(x, *dx));
    }
    let mut at = placed + Duration::from_millis(at_ms);
    let mut sent_first = None;
    let mut times: Vec<i64> = Vec::new();
    let (mut late_us, mut too_late) = (0, false);
    for (i, s) in odd.iter().enumerate() {
        at += Duration::from_millis(s.later);
        pace(at);
        if i > 0 && s.later >= 5 {
            // What the reports before it sent has to be there first.
            let start = Instant::now();
            while mac.is_grabbed() && sent().abs() < 100.0 && start.elapsed() < Duration::from_millis(10) {
                std::hint::spin_loop();
            }
            sent_first = Some(sent());
        }
        let now = Instant::now();
        late_us = late_us.max(micros(at, now));
        let since_last = times.last().map_or(0, |last| micros(placed, now) - last);
        too_late |= s.later < 40 && since_last > 35_000;
        times.push(micros(placed, now));
        report(*s);
    }
    too_late |= odd.iter().all(|s| s.later < 40) && placed.elapsed() > Duration::from_millis(45);
    if scene.goes_on {
        for _ in 0..10 {
            at += Duration::from_millis(1);
            pace(at);
            mac.hid(HAND, 0.0);
        }
    }
    let put_at = odd.iter().rev().find(|s| s.real).map_or(x, |s| s.x) + if scene.goes_on { 10.0 * HAND } else { 0.0 };
    let record = mac.hand_overs();
    let since = record.iter().skip_while(|(_, w)| *w != HandOver::Placed);
    let gave_away = since.clone().find(|(_, w)| *w == HandOver::Grabbed).map(|(at, _)| micros(placed, *at));
    let reports = since.take_while(|(_, w)| *w != HandOver::Grabbed).filter(|(_, w)| *w == HandOver::Hand).count();
    let (host, end_x, end_y) = rig.settle()?;
    let kept = gave_away.is_none() && host == 0 && rig.epoch() == epoch;
    let sent = sent();
    let end = format!("{} ({end_x:.1}, {end_y:.1})", ["Mac", "Windows", "the computer left of the Mac"][host]);
    let misplaced = host == 0 && ((end_x - put_at).abs() > 0.5 || (end_y - scene.entry_y).abs() > 0.5);
    let line = format!(
        "odd reports at us {times:?}, given away at us {} after {} reports, sent to Windows {:.1} + {:.1} = {sent:.1}, ended on {end}",
        gave_away.map_or("-".into(), |t| t.to_string()),
        gave_away.map_or("-".into(), |_| reports.to_string()),
        sent_first.unwrap_or(sent),
        sent_first.map_or(0.0, |first| sent - first),
    );
    Ok((Played { kept, sent_first: sent_first.unwrap_or(sent), sent, end, misplaced, late_us, too_late }, line))
}

/// More than this arriving on Windows is no hand of these scripts (they move 9 units at most).
const LARGE: f64 = 24.0;

/// What a scenario has to hold.
#[derive(Clone, Copy, PartialEq)]
enum Want {
    /// The Mac keeps the cursor and nothing large goes to Windows.
    Kept,
    /// The odd report gives the cursor away, and the LAST one sends no more than the hand's own
    /// move. A play whose cursor stays never gets there and fails: it would show nothing.
    LastIsTheHand,
}

fn directed(name: &str, scene: Scene, lead: &[f64], odd: &[Shot], want: Want) {
    // Only a report on the main display can leave to the left.
    let rig = mac_mac_windows(name.starts_with("other_display"), Link::Clean);
    let mac = &rig.hosts[0].mock;
    let mut wrong = Vec::new();
    // With the Mac's standstill repair, as it runs, and without.
    for repair in [true, false] {
        mac.set_standstill_repair(repair);
        let (mut played, mut failed, mut late, mut too_late, mut misplaced) = (0, 0, 0, 0, 0);
        let mut ends = Vec::new();
        for at_ms in AT_MS {
            for _ in 0..REPEATS {
                played += 1;
                let steps = mac.standstill_repair_steps();
                let (seen, line) = match come_home(&rig, scene, lead, odd, at_ms) {
                    Ok(played) => played,
                    Err(what) => {
                        failed += 1;
                        wrong.push(format!("repair {repair}, {at_ms} ms: setup: {what}"));
                        continue;
                    }
                };
                late += usize::from(seen.late_us > 1000);
                println!(
                    "directed {name}, lead {lead:?}, repair {repair}, {at_ms} ms: kept={} late_us={} too_late={} repair_steps={} | {line}",
                    seen.kept,
                    seen.late_us,
                    seen.too_late,
                    mac.standstill_repair_steps() - steps
                );
                if seen.too_late {
                    too_late += 1;
                    continue;
                }
                let last = seen.sent - seen.sent_first;
                let fault = match want {
                    Want::Kept => !seen.kept || seen.sent.abs() > LARGE || seen.misplaced,
                    Want::LastIsTheHand => seen.kept || last.abs() > LARGE,
                };
                misplaced += usize::from(seen.misplaced);
                ends.push((fault, seen.end.clone()));
                if fault {
                    failed += 1;
                    wrong.push(format!(
                        "repair {repair}, {at_ms} ms: kept={}, {:.1} units went to Windows, {last:.1} of them for the last report, the cursor ended on {}",
                        seen.kept, seen.sent, seen.end
                    ));
                }
            }
        }
        println!("directed {name}, repair {repair}: {failed} of {played} failed, {too_late} not judged (machine too slow), {late} over 1 ms late");
        bench(&format!("{name}{}", if repair { "" } else { ", no repair" }), played, failed, Some(misplaced), &ends, true);
        if too_late == played {
            wrong.push(format!("repair {repair}: no play was fast enough to say anything"));
        }
    }
    rig.stop();
    assert!(wrong.is_empty(), "{} failed:\n{}", wrong.len(), wrong.join("\n"));
}

// ---- h) The plain model again: the hand itself turns back for one report ----

/// One return with the hand going on inwards by `unit` every millisecond, from the end of the
/// grab on, except for one report of `back` units outwards `turn_ms` after the placement. Every
/// report carries its true place (`MockHandle::hid`). Returns whether the Mac kept the cursor.
fn turn_back(rig: &Rig, unit: f64, back: f64, turn_ms: u64, delay_ms: u64) -> Result<(bool, String), String> {
    let mac = &rig.hosts[0].mock;
    wait_at_the_windows_border(rig, ROW_Y)?;
    let first = |what: HandOver| mac.hand_overs().iter().find(|(_, w)| *w == what).map(|(at, _)| *at);
    mac.record_hand_overs();
    mac.delay_next_placement((delay_ms > 0).then(|| Duration::from_millis(delay_ms)));
    mac.hid(-HOME_STEP, 0.0);
    let deadline = Instant::now() + Duration::from_secs(2);
    let released = loop {
        if let Some(at) = first(HandOver::Released) {
            break at;
        }
        if Instant::now() > deadline {
            return Err("the cursor did not come home".into());
        }
        std::hint::spin_loop();
    };
    let epoch = rig.hosts[0].engine.test_focus_epoch();
    let mut turned = None;
    let mut left = 10;
    for tick in 1..200u64 {
        pace(released + Duration::from_millis(tick));
        let placed = first(HandOver::Placed);
        let due = placed.is_some_and(|at| Instant::now() >= at + Duration::from_millis(turn_ms));
        if turned.is_none() && due {
            let (on, x, _) = mac.cursor_pos();
            turned = Some((on, ENTRY_X - x, placed.map_or(0, |at| micros(at, Instant::now()))));
            mac.hid(back, 0.0);
        } else {
            mac.hid(-unit, 0.0);
            left -= u32::from(turned.is_some());
            if left == 0 {
                break;
            }
        }
    }
    let (on, inside, turned_us) = turned.ok_or("the hand never turned")?;
    let lost = first(HandOver::Grabbed).map(|at| micros(released, at));
    let (host, x, y) = rig.settle()?;
    let kept = lost.is_none() && host == 0 && rig.epoch() == epoch;
    Ok((
        kept,
        format!(
            "placed {} us after the release, turned at {turned_us} us, {inside:.2} units inside on display {on}, \
             given away {} us after the release, ended on computer {host} at ({x:.1}, {y:.1})",
            first(HandOver::Placed).map_or(-1, |at| micros(released, at)),
            lost.map_or("-".into(), |t| t.to_string()),
        ),
    ))
}

fn natural_reversal(unit: f64) {
    let rig = mac_mac_windows(false, Link::Clean);
    let (mut wrong, mut played) = (Vec::new(), 0);
    for delay_ms in [0, 4, 10] {
        let before = (played, wrong.len());
        let mut ends = Vec::new();
        for turn_ms in [3, 7, 14] {
            for back in [1.0, 2.0, 3.0] {
                for _ in 0..6 {
                    played += 1;
                    let case = format!("{unit} a report, back {back} at {turn_ms} ms, hand-over {delay_ms} ms");
                    match turn_back(&rig, unit, back, turn_ms, delay_ms) {
                        Err(what) => wrong.push(format!("{case}: setup: {what}")),
                        Ok((kept, line)) => {
                            println!("reversal {case}: kept={kept} | {line}");
                            let end = if kept { "Mac" } else { line.split("ended on ").nth(1).unwrap_or("-") };
                            ends.push((!kept, end.to_string()));
                            if !kept {
                                wrong.push(format!("{case}: {line}"));
                            }
                        }
                    }
                    rig.hosts[0].mock.delay_next_placement(None);
                }
            }
        }
        let cell = format!("natural reversal, {unit} a report, {delay_ms} ms");
        bench(&cell, played - before.0, wrong.len() - before.1, None, &ends, false);
    }
    rig.stop();
    println!("reversal {unit} a report: {} of {played} failed", wrong.len());
    assert!(wrong.is_empty(), "{} of {played} failed:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
#[ignore = "measurement, simulated: the hand turns back for one report after the return, slow stroke"]
fn natural_reversal_slow() {
    natural_reversal(1.0);
}

#[test]
#[ignore = "measurement, simulated: the hand turns back for one report after the return, fast stroke"]
fn natural_reversal_fast() {
    natural_reversal(9.0);
}

// ---- Controls that have to go on working: the hand itself turns back, and means it ----

struct TurnedBack {
    /// The outward report that reaches the border, counted from 1.
    edge_at: usize,
    /// The outward report after which the Mac gave the cursor away.
    left_at: Option<usize>,
    sent: f64,
    /// Whether the cursor ended on the Windows computer, and where it ended.
    on_windows: bool,
    end: String,
}

/// One return, `inwards` reports of 9 units into the Mac, then reports of `unit` outwards from
/// `at_ms` after the placement on, until the Mac gives the cursor away. All of them through
/// [`MockHandle::hid`]: the place is where that movement leads, held at the border.
fn turn_back_and_leave(rig: &Rig, inwards: usize, unit: f64, at_ms: u64) -> Result<TurnedBack, String> {
    let mac = &rig.hosts[0].mock;
    let placed = return_to_the_mac(rig, ROW_Y)?;
    let before: Vec<usize> = rig.hosts[1..].iter().map(|h| h.mock.injected().len()).collect();
    for _ in 0..inwards {
        mac.hid(-9.0, 0.0);
    }
    let edge_at = (9.0 * inwards as f64 / unit).ceil() as usize;
    let mut left_at = None;
    for n in 1..=edge_at + 3 {
        pace(placed + Duration::from_millis(at_ms + n as u64 - 1));
        mac.hid(unit, 0.0);
        // From the border on, the next report waits for what this one does.
        let wait = Duration::from_millis(if n < edge_at { 0 } else { 10 });
        let start = Instant::now();
        while !mac.is_grabbed() && start.elapsed() < wait {
            std::hint::spin_loop();
        }
        if mac.is_grabbed() {
            left_at = Some(n);
            break;
        }
    }
    let (host, x, y) = rig.settle()?;
    Ok(TurnedBack {
        edge_at,
        left_at,
        sent: sent_since(&rig.hosts[1..], &before),
        on_windows: host == 1,
        end: format!("{} ({x:.1}, {y:.1})", ["Mac", "Windows"][host]),
    })
}

/// `must`: a cursor that does not leave at the border, or at most one report later, is a
/// failure. Otherwise the plays are only recorded.
fn the_hand_leaves_again(inwards: &[usize], units: &[f64], must: bool) {
    let rig = mac_mac_windows(false, Link::Clean);
    let mac = &rig.hosts[0].mock;
    let mut wrong = Vec::new();
    for repair in [true, false] {
        mac.set_standstill_repair(repair);
        for &inwards in inwards {
            for &unit in units {
                let cell = format!(
                    "{}{} units in, then reports of {unit} outwards{}",
                    if must { "" } else { "record: " },
                    9 * inwards,
                    if repair { "" } else { ", no repair" }
                );
                let (mut failed, mut ends, mut on) = (0, Vec::new(), Vec::new());
                for at_ms in AT_MS {
                    let fault = match turn_back_and_leave(&rig, inwards, unit, at_ms) {
                        Err(what) => Some(format!("setup: {what}")),
                        Ok(play) => {
                            let left = play.left_at.map_or("never".into(), |n| n.to_string());
                            let what = format!(
                                "at the border with report {}, left with {left}, {:.1} units sent, ended on {}",
                                play.edge_at, play.sent, play.end
                            );
                            println!("turned back, {cell}, {at_ms} ms: {what}");
                            on.push(left);
                            let in_time = play.left_at.is_some_and(|n| n <= play.edge_at + 1);
                            let fault = must && !(in_time && play.on_windows);
                            ends.push((fault, play.end));
                            fault.then_some(what)
                        }
                    };
                    if let Some(what) = fault {
                        failed += 1;
                        wrong.push(format!("{cell}, {at_ms} ms: {what}"));
                    }
                }
                bench(&format!("{cell}: left with report {}", on.join(" ")), AT_MS.len(), failed, None, &ends, true);
            }
        }
    }
    rig.stop();
    assert!(wrong.is_empty(), "{} failed:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
#[ignore = "directed, simulated, control: a hand that really turns back leaves the Mac at the border"]
fn a_real_fast_turn_back_leaves_again() {
    the_hand_leaves_again(&[1, 5], &[20.0, 60.0, 150.0], true);
}

#[test]
#[ignore = "directed, simulated, record only: one very large real report outwards after 9 units in"]
fn one_very_large_real_report_outwards() {
    the_hand_leaves_again(&[1], &[300.0, 700.0], false);
}

// ---- The travel made between the release and the placement ----

/// The hand moves `early` times while the grab is over and the entry placement waits, then three
/// times after it, each time 9 units inwards. Returns how far the cursor is from where all of it
/// leads, in units; positive is short of it.
fn travel_lost(rig: &Rig, early: u32) -> Result<f64, String> {
    const UNIT: f64 = 9.0;
    let mac = &rig.hosts[0].mock;
    let play = || {
        wait_at_the_windows_border(rig, ROW_Y)?;
        let own = mac.injected().len();
        mac.record_hand_overs();
        mac.gate(true, false);
        mac.hid(-HOME_STEP, 0.0);
        let came = |what: HandOver| {
            wait_until(Duration::from_secs(2), || mac.hand_overs().iter().any(|(_, w)| *w == what))
        };
        if !came(HandOver::Released) {
            return Err("setup: no release".into());
        }
        for _ in 0..early {
            mac.hid(-UNIT, 0.0);
        }
        if mac.hand_overs().iter().any(|(_, w)| *w == HandOver::Placed) {
            return Err("setup: the placement did not wait".into());
        }
        mac.gate(false, false);
        if !came(HandOver::Placed) {
            return Err("setup: no placement".into());
        }
        wait_for_the_rest(mac, own, 0.2)?;
        for _ in 0..3 {
            mac.hid(-UNIT, 0.0);
        }
        let want = ENTRY_X - HOME_STEP / 2.0 - UNIT * f64::from(early + 3);
        match rig.settle()? {
            (0, x, y) if (y - ROW_Y).abs() <= TOLERANCE => Ok(x - want),
            (host, x, y) => Err(format!("the cursor is on computer {host} at ({x:.1}, {y:.1})")),
        }
    };
    let result = play();
    mac.gate(false, false);
    result
}

fn travel_is_kept(early: &[u32]) {
    let rig = mac_mac_windows(false, Link::Clean);
    let mut wrong = Vec::new();
    for &early in early {
        let mut failed = 0;
        let mut ends = Vec::new();
        for _ in 0..2 {
            let result = match travel_lost(&rig, early) {
                Ok(lost) if lost.abs() <= TOLERANCE => Ok(()),
                Ok(lost) => Err(format!("the cursor is {lost:.1} units short")),
                Err(what) => Err(what),
            };
            println!("travel, {early} reports before the placement: {result:?}");
            ends.push((result.is_err(), result.clone().err().unwrap_or("Mac, where the hand put it".into())));
            if let Err(what) = result {
                failed += 1;
                wrong.push(format!("{early} reports before the placement: {what}"));
            }
        }
        bench(&format!("travel, {early} reports before the placement"), 2, 0, Some(failed), &ends, true);
    }
    rig.stop();
    assert!(wrong.is_empty(), "{} failed:\n{}", wrong.len(), wrong.join("\n"));
}

#[test]
#[ignore = "open fault, simulated: movement between the release and the entry placement is lost"]
fn travel_between_the_release_and_the_placement_is_kept() {
    travel_is_kept(&[1, 3, 6]);
}

#[test]
#[ignore = "directed, simulated, control: no movement between the release and the entry placement"]
fn travel_control_no_report_before_the_placement() {
    travel_is_kept(&[0]);
}

/// The hand's own move in the reports that also hold the displacement.
const HAND: f64 = -3.0;

const HIGH_Y: f64 = 100.0;
const ON: Scene = Scene { goes_on: true, ..PLAIN };
const ON_HIGH: Scene = Scene { entry_y: HIGH_Y, goes_on: true };

macro_rules! directed {
    ($($(#[$doc:meta])* $name:ident: $reason:literal, $scene:expr, $lead:expr, $odd:expr, $want:expr;)*) => {$(
        $(#[$doc])*
        #[test]
        #[ignore = $reason]
        fn $name() {
            directed(stringify!($name), $scene, $lead, &$odd, $want);
        }
    )*};
}

directed! {
    /// a) A report still located at the entry point, one unit outwards. The guard is still on.
    stale_tip_alone: "directed, simulated: an old report at the border as the first after the return", PLAIN, ALONE, [stale(ENTRY_X, 1.0)], Want::Kept;
    stale_tip_before_clearance: "directed, simulated: an old report at the border, entry guard still on", PLAIN, NOT_CLEARED, [stale(ENTRY_X, 1.0)], Want::Kept;
    stale_tip_after_one_report_inwards: "directed, simulated: an old report at the border after 9 units inwards", PLAIN, ONE_CLEARING, [stale(ENTRY_X, 1.0)], Want::Kept;
    stale_tip_after_three_reports_inwards: "directed, simulated: an old report at the border after 3 x 3 units inwards", PLAIN, THREE_CLEARING, [stale(ENTRY_X, 1.0)], Want::Kept;
    stale_tip_control_inside_after_one: "directed, simulated, control: the same report 8 units inside", PLAIN, ONE_CLEARING, [shot(ENTRY_X - 8.0, 1.0)], Want::Kept;
    stale_tip_control_inside_after_three: "directed, simulated, control: the same report 8 units inside", PLAIN, THREE_CLEARING, [shot(ENTRY_X - 8.0, 1.0)], Want::Kept;

    /// e) A report 40 units inside that its own delta does not explain, then one unit outwards
    /// at the border: what the first would clear counts while it is doubted.
    short_doubt: "directed, simulated: a doubted report 40 units inside, then one unit outwards at the border", PLAIN, ALONE, [stale(1399.0, HAND), after(1, stale(ENTRY_X, 1.0))], Want::Kept;
    short_doubt_control_from_the_centre: "directed, simulated, control: the first report at the display centre", PLAIN, ALONE, [at_park(HAND), after(1, stale(ENTRY_X, 1.0))], Want::Kept;
    /// f) The same with a first report near enough to be believed at once.
    small_step_back: "directed, simulated: a report 19 units inside, then one unit outwards at the border", PLAIN, ALONE, [stale(1420.0, -1.0), after(1, stale(ENTRY_X, 1.0))], Want::Kept;
    small_step_back_control: "directed, simulated, control: a first report 7 units inside does not end the guard", PLAIN, ALONE, [stale(1432.0, -1.0), after(1, stale(ENTRY_X, 1.0))], Want::Kept;
    small_step_back_control_never_at_the_border: "directed, simulated, control: the second report 20 units inside", PLAIN, ALONE, [stale(1420.0, -1.0), after(1, stale(1419.0, 1.0))], Want::Kept;
    /// g) A report at the left border of the main display, with a third computer beyond it.
    other_display_left_border: "directed, simulated: a report at the far border of the other display", PLAIN, ALONE, [stale(-MAC_SECOND_LEFT, HAND)], Want::Kept;
    other_display_control_inside: "directed, simulated, control: a report inside the other display", PLAIN, ALONE, [stale(100.0 - MAC_SECOND_LEFT, HAND)], Want::Kept;

    other_display_control_same_report_on_the_second: "directed, simulated, control: the same report at the left border of the second display", PLAIN, ALONE, [stale(0.0, HAND)], Want::Kept;

    /// b) A report at the border whose delta holds the way from the park to the entry point.
    displacement_alone: "directed, simulated: park-to-entry distance in the first report after the return", PLAIN, ALONE, [shot(ENTRY_X, JUMP + HAND)], Want::Kept;
    displacement_before_clearance: "directed, simulated: park-to-entry distance in a report, entry guard still on", PLAIN, NOT_CLEARED, [shot(ENTRY_X, JUMP + HAND)], Want::Kept;
    displacement_after_one_report_inwards: "directed, simulated: park-to-entry distance in a report after 9 units inwards", PLAIN, ONE_CLEARING, [shot(ENTRY_X, JUMP + HAND)], Want::Kept;
    displacement_after_three_reports_inwards: "directed, simulated: park-to-entry distance in a report after 3 x 3 units inwards", PLAIN, THREE_CLEARING, [shot(ENTRY_X, JUMP + HAND)], Want::Kept;
    displacement_control_alone: "directed, simulated, control: only the hand's own move", PLAIN, ALONE, [shot(ENTRY_X + HAND, HAND)], Want::Kept;
    displacement_control_after_one: "directed, simulated, control: only the hand's own move", PLAIN, ONE_CLEARING, [shot(ENTRY_X - 9.0 + HAND, HAND)], Want::Kept;
    displacement_control_after_three: "directed, simulated, control: only the hand's own move", PLAIN, THREE_CLEARING, [shot(ENTRY_X - 9.0 + HAND, HAND)], Want::Kept;

    /// b1) The placement comes back as movement in one report, then the hand goes on inwards.
    jump_first_then_inwards: "directed, simulated: the placement as movement in the first report, then normal reports", ON, ALONE, [with_the_jump(ROW_Y)], Want::Kept;
    /// b2) The same after 9 units inwards.
    jump_after_clearance_then_inwards: "directed, simulated: the placement as movement after 9 units inwards, then normal reports", ON, ONE_CLEARING, [with_the_jump(ROW_Y)], Want::Kept;
    /// d) A queued report from the park point, the placement as movement, then the hand.
    old_park_and_jump_then_inwards: "directed, simulated: a report from the park point, the placement as movement, then normal reports", ON, ALONE, [at_park(HAND), after(1, with_the_jump(ROW_Y))], Want::Kept;
    /// v) b1 and d with an entry away from the height of the park point.
    jump_first_then_inwards_at_y_100: "directed, simulated: as jump_first_then_inwards, entry at y = 100", ON_HIGH, ALONE, [with_the_jump(HIGH_Y)], Want::Kept;
    old_park_and_jump_then_inwards_at_y_100: "directed, simulated: as old_park_and_jump_then_inwards, entry at y = 100", ON_HIGH, ALONE, [at_park(HAND), after(1, with_the_jump(HIGH_Y))], Want::Kept;

    /// c) After b) gave the cursor away, the first report at the new park point holds the hand
    /// only. The raw delta of b) is remembered as the hand's last movement.
    double_hint_after_one: "directed, simulated: a small report within 40 ms of a give-away by displacement", PLAIN, ONE_CLEARING, [shot(ENTRY_X, JUMP + HAND), after(8, at_park(HAND))], Want::LastIsTheHand;
    double_hint_after_three: "directed, simulated: a small report within 40 ms of a give-away by displacement", PLAIN, THREE_CLEARING, [shot(ENTRY_X, JUMP + HAND), after(8, at_park(HAND))], Want::LastIsTheHand;
    double_hint_control_with_the_jump: "directed, simulated, control: the second report does hold the park jump", PLAIN, ONE_CLEARING, [shot(ENTRY_X, JUMP + HAND), after(8, at_park(HAND - JUMP))], Want::LastIsTheHand;
    double_hint_control_later: "directed, simulated, control: the second report comes after 60 ms", PLAIN, ONE_CLEARING, [shot(ENTRY_X, JUMP + HAND), after(60, at_park(HAND))], Want::LastIsTheHand;

    /// d) Entry guard still on: a report from the old park point, then b).
    old_park_then_displacement_alone: "directed, simulated: a report from the park point, then the displacement", PLAIN, ALONE, [at_park(HAND), after(1, shot(ENTRY_X, JUMP + HAND))], Want::Kept;
    old_park_then_displacement_before_clearance: "directed, simulated: a report from the park point, then the displacement, guard still on", PLAIN, NOT_CLEARED, [at_park(HAND), after(1, shot(ENTRY_X, JUMP + HAND))], Want::Kept;
    old_park_control_then_one_unit_outwards: "directed, simulated, control: a report from the park point, then one unit outwards", PLAIN, ALONE, [at_park(HAND), after(1, shot(ENTRY_X, 1.0))], Want::Kept;
    old_park_control_then_the_hand: "directed, simulated, control: a report from the park point, then the hand's own move", PLAIN, ALONE, [at_park(HAND), after(1, shot(ENTRY_X + HAND, HAND))], Want::Kept;
    /// d) and then c): the small report after the give-away.
    old_park_then_displacement_then_the_hand: "directed, simulated: the small report after the give-away of old_park_then_displacement", PLAIN, ALONE, [at_park(HAND), after(1, shot(ENTRY_X, JUMP + HAND)), after(8, at_park(HAND))], Want::LastIsTheHand;
}

// ---- A park shortly before the return: its displacement comes after the release ----
//
// ASSUMED, see `LateJump`: a displacement that no report carried before the release comes in a
// report of the free cursor. The real backend corrects such a report during a grab only.

/// What the hand moves inwards in every report, one a millisecond.
const STEADY: f64 = 2.0;
/// How long the hand comes towards the border before it crosses, in reports.
const APPROACH: u64 = 125;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arrives {
    /// With no report at all.
    Never,
    /// With the first report after the park, as in the bench's own model.
    BeforeRelease,
    BeforePlacement,
    /// With this report after the placement (and after the catch-up travel, if any).
    Report(u32),
}

/// What becomes of the reports from the one that crosses the Windows border on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    No,
    /// They do not come; their travel is in the report that `Arrives` names.
    Summed,
    /// Those made before the release come right after it, a third of a millisecond apart, each
    /// with its own movement and its old place: the park point, or drifting away from it. All
    /// of them before the entry placement, or all behind it.
    Queued { drifting: bool, behind: bool },
}

/// A return up to the moment the cursor left again, or 22 reports.
struct Return {
    released: Instant,
    /// From the entry placement to the new grab.
    left_us: Option<i64>,
    /// Reports that reached the Mac's tap between the release and the new grab.
    reports: usize,
    /// How far inside the cursor was before the report that carried the displacement.
    inside: Option<f64>,
    /// How far inside the hand puts a cursor that stays, where the cell defines it. The report
    /// between the release and the placement is not in it: that it is lost is a fault of its
    /// own (`travel_between_the_release_and_the_placement_is_kept`).
    ends_inside: Option<f64>,
    /// What each other computer had been made to do at the release.
    before: Vec<usize>,
}

/// The last report before the border: with 9 units left over that follow the cursor to the Mac
/// (the catch-up travel, which ends the entry guard), or with next to none.
fn home_step(catch_up: bool) -> f64 {
    -HOME_STEP / 2.0 - if catch_up { 9.0 } else { HOME_STEP / 2.0 }
}

/// From the report that crosses the Windows border on. The hand goes on inwards all the time and
/// stops when the cursor has left the Mac again.
fn through_the_release(rig: &Rig, arrives: Arrives, catch_up: bool, hold: Hold) -> Result<Return, String> {
    let mac = &rig.hosts[0].mock;
    let first = |what: HandOver| mac.hand_overs().iter().find(|(_, w)| *w == what).map(|(at, _)| *at);
    let own = mac.injected().len();
    let rest = if catch_up { 9.0 } else { HOME_STEP / 2.0 };
    let ends_inside = (hold == Hold::No).then_some(rest + 22.0 * STEADY);
    mac.record_hand_overs();
    let gated = arrives == Arrives::BeforePlacement || matches!(hold, Hold::Queued { behind: false, .. });
    mac.gate(gated, false);
    mac.hid(home_step(catch_up), 0.0);
    mac.hold_mac_reports(hold == Hold::Summed);
    let kept_back = std::cell::Cell::new(0u32);
    let start = Instant::now();
    let mut tick = 0;
    let wait_for = |what: HandOver, tick: &mut u64| loop {
        if let Some(at) = first(what) {
            return Ok(at);
        }
        if start.elapsed() > Duration::from_secs(2) {
            return Err(format!("no {what:?}: the cursor did not come home"));
        }
        if hold != Hold::No && Instant::now() >= start + Duration::from_millis(*tick + 1) {
            *tick += 1;
            match hold {
                Hold::Summed => {
                    mac.hid(-STEADY, 0.0);
                }
                _ => kept_back.set(kept_back.get() + 1),
            }
        }
        std::hint::spin_loop();
    };
    let released = wait_for(HandOver::Released, &mut tick)?;
    let before = rig.hosts[1..].iter().map(|h| h.mock.injected().len()).collect();
    let mut inside = None;
    let queued = |drifting: bool| {
        let from = Instant::now();
        for i in 0..kept_back.take() {
            pace(from + Duration::from_micros(u64::from(i) * 333));
            let drift = if drifting { STEADY * f64::from(i) } else { 0.0 };
            mac.mac_report(MAC_SECOND_LEFT + PARK_X - drift, PARK_Y, -STEADY, 0.0, false);
        }
    };
    if let Hold::Queued { drifting, behind: false } = hold {
        queued(drifting);
    }
    if arrives == Arrives::BeforePlacement {
        mac.withhold_mac_jump(false);
        mac.hid(-STEADY, 0.0);
    }
    if gated && first(HandOver::Placed).is_some() {
        return Err("the placement did not wait".into());
    }
    mac.gate(false, false);
    let placed = wait_for(HandOver::Placed, &mut tick)?;
    wait_for_the_rest(mac, own, if catch_up { 8.0 } else { 0.2 })?;
    if let Hold::Queued { drifting, behind: true } = hold {
        queued(drifting);
    }
    let from = Instant::now();
    for n in 1..=22u32 {
        pace(from + Duration::from_millis(u64::from(n - 1)));
        if arrives == Arrives::Report(n) {
            inside = Some(ENTRY_X - mac.cursor_pos().1);
            mac.withhold_mac_jump(false);
            mac.hold_mac_reports(false);
        }
        mac.hid(-STEADY, 0.0);
        if mac.is_grabbed() {
            break;
        }
    }
    let record = mac.hand_overs();
    let left_us = first(HandOver::Grabbed).map(|at| micros(placed, at));
    let reports = record
        .iter()
        .skip_while(|(_, w)| *w != HandOver::Released)
        .take_while(|(_, w)| *w != HandOver::Grabbed)
        .filter(|(_, w)| *w == HandOver::Hand)
        .count();
    Ok(Return { released, left_us, reports, inside, ends_inside, before })
}

/// How a return ended: whether the cursor left the Mac again, what was sent after it and where
/// it rests; and whether it stayed somewhere else than the hand put it.
fn ending(rig: &Rig, way: &Return) -> Result<(bool, bool, f64, String), String> {
    let (host, x, y) = rig.settle()?;
    let sent = sent_since(&rig.hosts[1..], &way.before);
    let name = ["Mac", "Windows, over the right border", "the computer left of the Mac, over the left border"][host];
    let left = way.left_us.is_some() || host != 0;
    let misplaced = !left && way.ends_inside.is_some_and(|inside| (ENTRY_X - x - inside).abs() > 1.0);
    Ok((left, misplaced, sent, format!("{name} ({x:.1}, {y:.1})")))
}

/// The hand comes home in steady reports. `repark` milliseconds before it crosses, the parked
/// cursor is parked again with this displacement, which `arrives` later.
fn steady_return(
    rig: &Rig,
    repark: Option<(u64, f64)>,
    arrives: Arrives,
    place: LateJump,
    catch_up: bool,
    hold: Hold,
) -> Result<Return, String> {
    steady_return_with(rig, repark, false, arrives, place, catch_up, hold)
}

/// The same, with the displacement split over two reports if `in_halves`.
fn steady_return_with(
    rig: &Rig,
    repark: Option<(u64, f64)>,
    in_halves: bool,
    arrives: Arrives,
    place: LateJump,
    catch_up: bool,
    hold: Hold,
) -> Result<Return, String> {
    let mac = &rig.hosts[0].mock;
    mac.set_mac_late_jump(None);
    wait_at_the_windows_border(rig, ROW_Y)?;
    mac.hid(STEADY * APPROACH as f64, 0.0);
    std::thread::sleep(Duration::from_millis(200));
    mac.set_mac_late_jump(Some(place));
    if in_halves {
        mac.split_mac_jump();
    }
    let start = Instant::now();
    for i in 0..APPROACH {
        pace(start + Duration::from_millis(i));
        if let Some((_, jump)) = repark.filter(|(ms, _)| *ms == APPROACH - i) {
            mac.withhold_mac_jump(arrives != Arrives::BeforeRelease);
            mac.repark_after_drift(jump);
        }
        mac.hid(-STEADY, 0.0);
    }
    pace(start + Duration::from_millis(APPROACH));
    let mut way = through_the_release(rig, arrives, catch_up, hold)?;
    if place == LateJump::PlaceHoldsJump && repark.is_some() && !matches!(arrives, Arrives::Never | Arrives::BeforeRelease) {
        // The displacement moves the cursor too.
        way.ends_inside = None;
    }
    Ok(way)
}

/// The plays of one cell.
#[derive(Default)]
struct Cell {
    plays: usize,
    /// Of each play whose cursor left: µs from the placement, reports, units sent.
    left: Vec<(i64, i64, i64)>,
    /// What went wrong, one line a play.
    wrong: Vec<String>,
    /// Whether each play went wrong, and where its cursor ended.
    ends: Vec<(bool, String)>,
    misplaced: usize,
}

/// Counts of plays that agree in everything but the time of the park.
#[derive(Default)]
struct Cells(std::collections::BTreeMap<String, Cell>);

impl Cells {
    /// Print the play and count it. Returns whether the cursor left the Mac again.
    fn add(&mut self, rig: &Rig, cell: String, detail: &str, way: Result<Return, String>) -> bool {
        let entry = self.0.entry(cell.clone()).or_default();
        entry.plays += 1;
        let ended = way.and_then(|way| ending(rig, &way).map(|end| (way, end)));
        match ended {
            Err(what) => {
                println!("park {cell}, {detail}: setup: {what}");
                entry.wrong.push(format!("setup: {what}"));
                false
            }
            Ok((way, (left, misplaced, sent, end))) => {
                println!(
                    "park {cell}, {detail}: left={left} at_us={} reports={} inside={} sent={sent:.1} ended on {end}",
                    way.left_us.map_or("-".into(), |t| t.to_string()),
                    way.reports,
                    way.inside.map_or("-".into(), |x| format!("{x:.1}")),
                );
                entry.ends.push((left || misplaced, end.clone()));
                if misplaced {
                    entry.misplaced += 1;
                    let inside = way.ends_inside.unwrap_or_default();
                    entry.wrong.push(format!("misplaced: {end}, the hand put it {inside:.1} inside"));
                }
                if left {
                    entry.left.push((way.left_us.unwrap_or(-1), way.reports as i64, sent.round() as i64));
                    entry.wrong.push(format!("{} units, {end}", sent.round()));
                }
                left
            }
        }
    }

    /// The table, then a failure if any cursor left the Mac again.
    fn done(self, name: &str) {
        println!("cells {name} | cell | left of N | us from the placement min/median/max | reports | units sent | ends (first)");
        let mut wrong = Vec::new();
        for (cell, Cell { plays: n, left, wrong: what, ends, misplaced }) in self.0 {
            bench(&format!("{name}: {cell}"), n, what.len(), Some(misplaced), &ends, true);
            let column = |get: fn(&(i64, i64, i64)) -> i64| spread(left.iter().map(get).collect());
            println!(
                "cells {name} | {cell} | {} of {n} | {} | {} | {} | {}",
                left.len(),
                column(|l| l.0),
                column(|l| l.1),
                column(|l| l.2),
                what.first().map_or("-", String::as_str),
            );
            if !what.is_empty() {
                wrong.push(format!("{cell}: {} of {n}: {}", what.len(), what[0]));
            }
        }
        assert!(wrong.is_empty(), "{} cells in which the Mac did not keep the cursor:\n{}", wrong.len(), wrong.join("\n"));
    }
}

const PLACES: [LateJump; 2] = [LateJump::PlaceFollowsHand, LateJump::PlaceHoldsJump];

fn fresh_repark(place: LateJump) {
    let rig = mac_mac_windows(false, Link::Clean);
    let mut cells = Cells::default();
    use Arrives::*;
    for jump in [100.0, 250.0, 450.0] {
        for arrives in [BeforeRelease, BeforePlacement, Report(1), Report(3), Report(6), Report(12)] {
            for catch_up in [false, true] {
                // The mock does nothing with the time since the park, so these are repeats.
                for ms in [5, 120] {
                    let way = steady_return(&rig, Some((ms, jump)), arrives, place, catch_up, Hold::No);
                    let cell = format!("{place:?}, jump {jump:+}, {arrives:?}, catch-up {catch_up}");
                    cells.add(&rig, cell, &format!("re-park {ms} ms before"), way);
                }
            }
        }
    }
    rig.stop();
    cells.done("fresh re-park");
}

#[test]
#[ignore = "directed, simulated: a re-park shortly before the return, its jump late, the place without it"]
fn fresh_repark_place_follows_the_hand() {
    fresh_repark(LateJump::PlaceFollowsHand);
}

#[test]
#[ignore = "directed, simulated: a re-park shortly before the return, its jump late, the place with it"]
fn fresh_repark_place_holds_the_jump() {
    fresh_repark(LateJump::PlaceHoldsJump);
}

#[test]
#[ignore = "directed, simulated, control: no re-park, and a re-park with an inward jump"]
fn fresh_repark_controls() {
    let rig = mac_mac_windows(false, Link::Clean);
    let mut cells = Cells::default();
    use Arrives::*;
    for place in PLACES {
        for catch_up in [false, true] {
            for n in 0..2 {
                let way = steady_return(&rig, None, Never, place, catch_up, Hold::No);
                cells.add(&rig, format!("no re-park, {place:?}, catch-up {catch_up}"), &format!("play {n}"), way);
            }
            for arrives in [BeforeRelease, BeforePlacement, Report(1), Report(3), Report(6), Report(12)] {
                for ms in [30, 70] {
                    let way = steady_return(&rig, Some((ms, -250.0)), arrives, place, catch_up, Hold::No);
                    let cell = format!("{place:?}, jump -250, {arrives:?}, catch-up {catch_up}");
                    cells.add(&rig, cell, &format!("re-park {ms} ms before"), way);
                }
            }
        }
    }
    rig.stop();
    cells.done("controls");
}

#[test]
#[ignore = "directed, simulated: the late jump of a re-park in two reports, both directions"]
fn late_jump_split_over_two_reports() {
    let rig = mac_mac_windows(false, Link::Clean);
    let mut cells = Cells::default();
    for place in PLACES {
        for jump in [100.0, 250.0, 450.0, -100.0, -250.0, -450.0] {
            for report in [1, 3, 6] {
                for catch_up in [false, true] {
                    for ms in [30, 70] {
                        let arrives = Arrives::Report(report);
                        let way = steady_return_with(&rig, Some((ms, jump)), true, arrives, place, catch_up, Hold::No);
                        let cell = format!("{place:?}, jump {jump:+} in halves, {arrives:?}, catch-up {catch_up}");
                        cells.add(&rig, cell, &format!("re-park {ms} ms before"), way);
                    }
                }
            }
        }
    }
    rig.stop();
    cells.done("late jump in halves");
}

/// Reports that still name the park point after the grant, `parked` of them with the movement
/// `parked_dx`, then one report of `step` units outwards at the entry point. The parked ones
/// come before the entry placement, or right behind it. The bit of travel left over from the
/// crossing report (a quarter of a unit) is applied before the step, or after it if `rest_last`.
fn park_pair(rig: &Rig, parked: u32, parked_dx: f64, behind: bool, step: f64, rest_last: bool) -> Result<Return, String> {
    let mac = &rig.hosts[0].mock;
    mac.set_mac_late_jump(None);
    wait_at_the_windows_border(rig, ROW_Y)?;
    let own = mac.injected().len();
    mac.record_hand_overs();
    mac.gate(true, true);
    mac.hid(-HOME_STEP, 0.0);
    let start = Instant::now();
    let wait_for = |what: HandOver| loop {
        if let Some((at, _)) = mac.hand_overs().iter().find(|(_, w)| *w == what) {
            return Ok(*at);
        }
        if start.elapsed() > Duration::from_secs(2) {
            return Err(format!("no {what:?}: the cursor did not come home"));
        }
        std::hint::spin_loop();
    };
    let released = wait_for(HandOver::Released)?;
    let before = rig.hosts[1..].iter().map(|h| h.mock.injected().len()).collect();
    if behind {
        mac.gate(false, true);
        wait_for(HandOver::Placed)?;
    }
    let from = Instant::now();
    for i in 1..=parked {
        pace(from + Duration::from_micros(400 * u64::from(i)));
        mac.mac_report(MAC_SECOND_LEFT + PARK_X, PARK_Y, parked_dx, 0.0, false);
    }
    mac.gate(false, true);
    let placed = wait_for(HandOver::Placed)?;
    let early = mac.hand_overs().iter().take_while(|(_, w)| *w != HandOver::Placed).filter(|(_, w)| *w == HandOver::Hand).count();
    // The record also holds the report that brought the cursor home.
    if early != 1 + if behind { 0 } else { parked as usize } {
        return Err(format!("{early} reports before the placement"));
    }
    if !rest_last {
        mac.gate(false, false);
        wait_for_the_rest(mac, own, 0.2)?;
    }
    mac.mac_report(MAC_SECOND_LEFT + ENTRY_X, ROW_Y, step, 0.0, true);
    mac.gate(false, false);
    let record = mac.hand_overs();
    let left_us = record.iter().find(|(_, w)| *w == HandOver::Grabbed).map(|(at, _)| micros(placed, *at));
    Ok(Return { released, left_us, reports: parked as usize + 1, inside: None, ends_inside: Some(0.0), before })
}

/// Whether the guard holds is all the test sees: its own state is private to the session.
#[test]
#[ignore = "directed, simulated: reports from the park point after the grant, then a small step outwards"]
fn parked_reports_then_a_small_step_outwards() {
    let rig = mac_mac_windows(false, Link::Clean);
    let mut cells = Cells::default();
    for (rest_last, rest) in [(false, "rest first"), (true, "rest last")] {
        for step in [1.0, 2.0, 3.0] {
            for n in 0..2 {
                let way = park_pair(&rig, 0, 0.0, false, step, rest_last);
                cells.add(&rig, format!("control, no parked report, then {step:+}, {rest}"), &format!("play {n}"), way);
            }
            for parked in [1, 2, 3, 6] {
                for parked_dx in [-2.0, 2.0] {
                    for behind in [false, true] {
                        for n in 0..1 {
                            let way = park_pair(&rig, parked, parked_dx, behind, step, rest_last);
                            let when = if behind { "behind" } else { "before" };
                            let cell = format!("{parked} parked of {parked_dx:+} {when} the placement, then {step:+}, {rest}");
                            cells.add(&rig, cell, &format!("play {n}"), way);
                        }
                    }
                }
            }
        }
    }
    rig.stop();
    cells.done("parked reports");
}

/// "The first try fails, the next one works": after a give-away by a fresh re-park the hand comes
/// home again at once. The stay is shorter than the 150 ms before which the backend never parks
/// a drifted cursor again, so there is no fresh displacement.
#[test]
#[ignore = "directed, simulated: a second return right after a give-away by a re-park"]
fn second_return_after_a_give_away_holds() {
    let rig = mac_mac_windows(false, Link::Clean);
    let (mac, win) = (&rig.hosts[0].mock, &rig.hosts[1].mock);
    let mut cells = Cells::default();
    let mut without_give_away = 0;
    for n in 0..10 {
        let first = steady_return(&rig, Some((30, 250.0)), Arrives::Report(1), LateJump::PlaceHoldsJump, true, Hold::No);
        let left = match first {
            Ok(Return { left_us: Some(_), .. }) => Instant::now(),
            Ok(_) => {
                // Nothing to return from: the play shows nothing, and must not pass.
                without_give_away += 1;
                cells.add(&rig, "second return".into(), "first", Err("not reached: the first return kept the cursor".into()));
                continue;
            }
            Err(what) => {
                cells.add(&rig, "second return".into(), "first", Err(what));
                continue;
            }
        };
        std::thread::sleep(Duration::from_millis(20));
        let x = win.cursor_pos().1;
        let steps = 60;
        let start = Instant::now();
        for i in 0..steps {
            pace(start + Duration::from_millis(i));
            mac.hid((HOME_STEP / 2.0 - x) / steps as f64, 0.0);
        }
        pace(start + Duration::from_millis(steps));
        let way = through_the_release(&rig, Arrives::Never, true, Hold::No);
        let stay = way.as_ref().map_or(-1, |w| micros(left, w.released) / 1000);
        cells.add(&rig, "second return".into(), &format!("play {n}, from x={x:.1}, stay {stay} ms"), way);
    }
    rig.stop();
    println!("second return: {without_give_away} of 10 first returns did not give the cursor away");
    cells.done("second return");
}

/// Reports that come after the release one by one, and nothing kept back as the control.
const KEPT_BACK: [(Hold, &str); 5] = [
    (Hold::Queued { drifting: false, behind: false }, "one by one from the park point, before the placement"),
    (Hold::Queued { drifting: false, behind: true }, "one by one from the park point, behind the placement"),
    (Hold::Queued { drifting: true, behind: false }, "one by one from near the park point, before the placement"),
    (Hold::Queued { drifting: true, behind: true }, "one by one from near the park point, behind the placement"),
    (Hold::No, "control, nothing kept back"),
];

/// No report comes from the crossing one until some reports after the release; then their travel
/// and the displacement come in one. The link is 5 ms late each way, so that the hand has
/// reports to lose before the release.
#[test]
#[ignore = "directed, simulated: reports held after a drift re-park, released on the Mac with the outward jump"]
fn held_after_a_drift_repark() {
    let rig = mac_mac_windows(false, Link::Delayed(5));
    let mut cells = Cells::default();
    for place in PLACES {
        for jump in [100.0, 250.0, 450.0] {
            for report in [1, 3, 6] {
                for catch_up in [false, true] {
                    for ms in [5, 70] {
                        let arrives = Arrives::Report(report);
                        let way = steady_return(&rig, Some((ms, jump)), arrives, place, catch_up, Hold::Summed);
                        let cell = format!("{place:?}, jump {jump:+}, {arrives:?}, catch-up {catch_up}");
                        cells.add(&rig, cell, &format!("re-park {ms} ms before"), way);
                    }
                }
            }
        }
    }
    for (hold, name) in KEPT_BACK {
        for catch_up in [false, true] {
            for ms in [5, 70] {
                let place = LateJump::PlaceFollowsHand;
                let way = steady_return(&rig, Some((ms, 250.0)), Arrives::Never, place, catch_up, hold);
                cells.add(&rig, format!("{name}, catch-up {catch_up}"), &format!("re-park {ms} ms before"), way);
            }
        }
    }
    rig.stop();
    cells.done("held after a re-park");
}

/// The last one is long enough for a drift re-park on a real Mac; here it has none.
const STAYS: [u64; 4] = [60, 100, 140, 430];

/// Across and home again: the only park is the first one, its jump goes
/// inwards (-719). It is withheld all the stay; the reports of the stay come without it, or the
/// hand could not come home at all. From the crossing report on they are held as above. A third
/// computer stands left of the Mac.
#[test]
#[ignore = "directed, simulated: reports held after a short stay, released on the Mac with the inward jump"]
fn held_after_a_short_stay() {
    let rig = mac_mac_windows(true, Link::Delayed(5));
    let mac = &rig.hosts[0].mock;
    let mut cells = Cells::default();
    let there_and_back = |stay: u64, arrives, place, catch_up, hold| -> Result<Return, String> {
        mac.set_mac_late_jump(None);
        wait_at_the_windows_border(&rig, ROW_Y)?;
        mac.hid(-20.0, 0.0);
        std::thread::sleep(Duration::from_millis(250));
        let (0, ..) = rig.settle()? else { return Err("not on the Mac".into()) };
        mac.set_cursor_pos(2, 1400.0, ROW_Y);
        mac.hid(1.0, 0.0);
        mac.set_mac_late_jump(Some(place));
        mac.withhold_mac_jump(true);
        // 38 units to the border, 22 beyond it.
        mac.hid(60.0, 0.0);
        let start = Instant::now();
        let half = stay / 2;
        for i in 0..2 * half {
            pace(start + Duration::from_millis(i));
            let way = if i < half { 20.0 } else { -42.0 + HOME_STEP / 2.0 };
            mac.hid(way / half as f64, 0.0);
        }
        pace(start + Duration::from_millis(stay));
        through_the_release(&rig, arrives, catch_up, hold)
    };
    for place in PLACES {
        for report in [1, 3, 6] {
            for catch_up in [false, true] {
                for stay in STAYS {
                    let arrives = Arrives::Report(report);
                    let way = there_and_back(stay, arrives, place, catch_up, Hold::Summed);
                    let cell = format!("{place:?}, jump -719, {arrives:?}, catch-up {catch_up}");
                    cells.add(&rig, cell, &format!("stay {stay} ms"), way);
                }
            }
        }
    }
    for (hold, name) in KEPT_BACK {
        for catch_up in [false, true] {
            for stay in STAYS {
                let way = there_and_back(stay, Arrives::Never, LateJump::PlaceFollowsHand, catch_up, hold);
                cells.add(&rig, format!("{name}, catch-up {catch_up}"), &format!("stay {stay} ms"), way);
            }
        }
    }
    rig.stop();
    cells.done("held after a short stay");
}
