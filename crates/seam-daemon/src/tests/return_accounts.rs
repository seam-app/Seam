//! What arrives on Windows when the Mac gives a cursor away right after its return: the first
//! step there, taken while the cursor still stands at its granted entry (`travel_max_units` in
//! `input-gauges.tsv`). Two questions, both simulated:
//!
//! 1. Reports that stand while one of them holds a park displacement: does the standstill
//!    repair carry the cursor over the border with it? The repair is the real one.
//! 2. No displacement anywhere: does our own bookkeeping of a stay on Windows come back as a
//!    step?
//!
//! That macOS sends such reports is an assumption.

use super::*;
use crate::input_gauges;

/// A border of the Mac with a 1920x1080 Windows screen beyond it.
#[derive(Debug, Clone, Copy)]
struct Border {
    name: &'static str,
    /// The direction out of the Mac.
    out: f64,
    /// The Windows computer beyond it.
    host: usize,
    /// The Mac's display at it, where that begins in the coordinates of the reports, and the
    /// entry point on it.
    display: u32,
    display_left: f64,
    entry_x: f64,
    /// Where the Mac parks a cursor that left here, as its backend does: the centre of the
    /// display, on it.
    park: (f64, f64),
}

const WIN_W: f64 = 1920.0;

impl Border {
    /// A quarter of a unit from the Mac, on Windows.
    fn wait_x(self) -> f64 {
        if self.out > 0.0 { HOME_STEP / 2.0 } else { WIN_W - 1.0 - HOME_STEP / 2.0 }
    }
}

/// A Mac between two Windows computers, whose screens begin `lower` units below its top.
struct Row {
    name: &'static str,
    rig: Rig,
    borders: [Border; 2],
    lower: f64,
}

impl Row {
    fn one_display(lower: i32) -> Self {
        let sides = vec![
            (Os::MacOs, MAC, vec![display(1, 2560, 1440)]),
            (Os::Windows, WIN, vec![display(3, 1920, 1080)]),
            (Os::Windows, WIN, vec![display(4, 1920, 1080)]),
        ];
        let row = [(0, 1, 0, 0, 2560, 1440), (1, 3, 2560, lower, 1920, 1080), (2, 4, -1920, lower, 1920, 1080)];
        let left = Border {
            name: "left edge",
            out: -1.0,
            host: 2,
            display: 1,
            display_left: 0.0,
            entry_x: 0.0,
            park: (1280.0, 720.0),
        };
        let right = Border { name: "right edge", out: 1.0, host: 1, entry_x: 2559.0, ..left };
        let rig = rig_of(sides, &row, Link::Clean);
        Self { name: "Mac 2560x1440", rig, borders: [left, right], lower: f64::from(lower) }
    }

    fn two_displays() -> Self {
        let mut second = display(2, 1080, 1920);
        second.local_x = 2560;
        second.primary = false;
        let sides = vec![
            (Os::MacOs, MAC, vec![display(1, 2560, 1440), second]),
            (Os::Windows, WIN, vec![display(3, 1920, 1080)]),
            (Os::Windows, WIN, vec![display(4, 1920, 1080)]),
        ];
        let row = [
            (0, 1, 0, 0, 2560, 1440),
            (0, 2, 2560, 0, 1080, 1920),
            (1, 3, 3640, 0, 1920, 1080),
            (2, 4, -1920, 0, 1920, 1080),
        ];
        let left = Border {
            name: "left edge",
            out: -1.0,
            host: 2,
            display: 1,
            display_left: 0.0,
            entry_x: 0.0,
            park: (1280.0, 720.0),
        };
        let right = Border {
            name: "right edge of the second",
            out: 1.0,
            host: 1,
            display: 2,
            display_left: 2560.0,
            entry_x: 1079.0,
            park: (540.0, 960.0),
        };
        let rig = rig_of(sides, &row, Link::Clean);
        Self { name: "Mac 2560x1440 + 1080x1920", rig, borders: [left, right], lower: 0.0 }
    }

    /// As [`wait_at_the_windows_border`], beyond `border`, at the height `y` of the Mac.
    fn wait_beyond(&self, border: Border, y: f64) -> Result<(), String> {
        let mac = &self.rig.hosts[0].mock;
        let (out, there_y) = (border.out, y - self.lower);
        for _ in 0..10 {
            // 200 ms of rest in all, more than any time limit of a return: `settle` ends with
            // its own share of it.
            std::thread::sleep(Duration::from_millis(200).saturating_sub(self.rig.quiet()));
            let (host, x, now_y) = self.rig.settle()?;
            if host == 0 {
                mac.set_cursor_pos(border.display, border.entry_x - 39.0 * out, y);
                mac.hid(out, 0.0);
                mac.hid(60.0 * out, 0.0);
            } else if host != border.host {
                // Beyond the other border, on its left if this one is on the right: home, 40
                // units into the Mac.
                mac.hid(if out > 0.0 { WIN_W + 40.0 - x } else { -40.0 - x }, 0.0);
            } else if (x - border.wait_x()).abs() < 1e-6 && (now_y - there_y).abs() < 1e-6 {
                return Ok(());
            } else {
                mac.hid(40.0 * out, there_y - now_y);
                let (host, x, _) = self.rig.settle()?;
                if host == border.host {
                    mac.hid(border.wait_x() - x, 0.0);
                }
            }
        }
        Err("could not bring the cursor to the Windows border".into())
    }
}

fn injected_x(events: &[InjectedEvent]) -> f64 {
    events.iter().map(|e| if let InjectedEvent::MoveRel { dx, .. } = e { *dx } else { 0.0 }).sum()
}

/// The first step on a computer after its last entry placement.
fn first_step(events: &[InjectedEvent]) -> Option<(f64, f64)> {
    let from = events.iter().rposition(|e| matches!(e, InjectedEvent::MoveAbs { .. })).map_or(0, |i| i + 1);
    events[from..].iter().find_map(|e| if let InjectedEvent::MoveRel { dx, dy } = e { Some((*dx, *dy)) } else { None })
}

/// Wait for the entry placement of a return that the last report began.
fn placed_on_the_mac(mac: &MockHandle) -> Result<Instant, String> {
    let start = Instant::now();
    loop {
        if let Some((at, _)) = mac.hand_overs().iter().find(|(_, w)| *w == HandOver::Placed) {
            return Ok(*at);
        }
        if start.elapsed() > Duration::from_secs(2) {
            return Err("the cursor did not come home".into());
        }
        std::hint::spin_loop();
    }
}

/// Wait until the injector has moved the Mac's cursor by `x` since event `own`.
fn made_up_for(mac: &MockHandle, own: usize, x: f64) -> Result<(), String> {
    let start = Instant::now();
    while injected_x(&mac.injected()[own..]) * x.signum() < x.abs() {
        if start.elapsed() > Duration::from_secs(1) {
            return Err("the travel after the grant did not come".into());
        }
        std::hint::spin_loop();
    }
    Ok(())
}

// ---- 1. Standing reports with a displacement in one of them ----

#[derive(Clone, Copy)]
struct Standing {
    border: Border,
    y: f64,
    /// Travel of the own hand that is made right after the placement: where the cursor stands.
    own: f64,
    /// What the hand moves inwards in every report.
    unit: f64,
    /// The displacement in one report, and which one, from 1.
    jump: (f64, f64),
    in_report: u32,
    /// From this report on the cursor follows the hand.
    follows_from: Option<u32>,
    /// A cursor that follows goes where the displacement leads too, as far as the border.
    holds: bool,
    /// The own travel is posted, but not applied before the report with the displacement has
    /// come: that one still names the entry point.
    posted: bool,
    repair: bool,
    want: Outcome,
}

/// What a play has to end with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Keeps,
    /// The hand means it: the cursor leaves with the report that holds the stroke.
    Leaves,
    /// Printed only.
    Open,
}

impl Standing {
    /// How far inside the hand has brought the cursor after all reports, if it stays. A report
    /// that stands moves nothing by itself; the repair makes up for it from the third on. What
    /// is only posted when the first report comes is where the cursor goes from then on.
    fn ends_inside(&self) -> f64 {
        let stood = self.follows_from.map_or(REPORTS, |from| from - 1);
        let made_up = self.repair && stood >= 3;
        HOME_STEP / 2.0 + self.own + self.unit * f64::from(REPORTS - if made_up { 0 } else { stood })
    }

    /// What the row assumes about the place that the report with the displacement names.
    fn assumes(&self) -> &'static str {
        if self.jump == (0.0, 0.0) {
            "-"
        } else if self.posted {
            "hand queued before the unapplied own move"
        } else if self.follows_from.is_none_or(|from| from > self.in_report) {
            "place stands"
        } else if self.holds {
            "place holds the jump"
        } else {
            "place follows the hand"
        }
    }
}

impl Standing {
    /// The row of the summary that this play belongs to.
    fn kind(&self, what: &str) -> String {
        format!(
            "{what}, {}, in report {}, {}, own travel {}{}",
            self.assumes(),
            if self.in_report < 6 { "1 to 5" } else { "6 or later" },
            if self.y == 720.0 { "mid height" } else { "near a corner" },
            if self.own == 0.0 { "0" } else { "9 to 195" },
            if self.repair { "" } else { ", no repair" }
        )
    }
}

const REPORTS: u32 = 12;

/// Own travel in units, and the length of the first step on the owner's Windows computer that
/// went with it: seven returns through the left edge. Printed beside the bench, never judged.
const MEASURED: [(f64, &str); 5] =
    [(0.0, "-"), (10.0, "1189, 1155"), (50.0, "1140"), (100.0, "1094"), (195.0, "852")];

/// One play of [`stand`].
struct Stood {
    gave_away: bool,
    /// The cursor stayed, but not where the hand put it.
    misplaced: bool,
    carried: u32,
    /// So slow that a time limit of the code may have passed: 40 ms of the remembered movement,
    /// 50 ms of doubt. Says nothing either way.
    too_late: bool,
    /// How much further inside than the hand put it a cursor stays, or how much further beyond
    /// the border one lands that had to leave.
    error: Option<f64>,
    /// From the report with the displacement or the stroke to the grab.
    left_us: Option<i64>,
    /// The length of the first step on Windows, if the cursor was given away.
    step: Option<f64>,
    line: String,
}

/// Why a cursor at the border does not leave, by the engine's own rule for borders.
fn at_the_border(row: &Row, border: Border, x: f64, y: f64) -> &'static str {
    use seam_core::layout::{check_local_exit_with_edge, Point, DEFAULT_CORNER_DEADZONE};
    let mac = &row.rig.hosts[0];
    let layout = mac.engine.snapshot().layout;
    let exits = |corner| {
        check_local_exit_with_edge(&layout, mac.id, border.display, Point::new(x, y), border.out, 0.0, corner).is_some()
    };
    match (exits(DEFAULT_CORNER_DEADZONE), exits(0.0)) {
        (true, _) => "open border",
        (false, true) => "closed corner",
        (false, false) => "no border",
    }
}

fn stand(row: &Row, s: Standing) -> Result<Stood, String> {
    let result = stand_and_report(row, s);
    // A play that ended early leaves nothing behind.
    row.rig.hosts[0].mock.gate(false, false);
    row.rig.hosts[0].mock.set_mac_posts_own_moves(false);
    result
}

fn stand_and_report(row: &Row, s: Standing) -> Result<Stood, String> {
    let mac = &row.rig.hosts[0].mock;
    let win = &row.rig.hosts[s.border.host].mock;
    let out = s.border.out;
    mac.set_standstill_repair(s.repair);
    row.wait_beyond(s.border, s.y)?;
    let own = mac.injected().len();
    let there = win.injected().len();
    mac.record_hand_overs();
    mac.gate(false, s.posted);
    // The rest of this report is the travel that is made up for on the Mac.
    mac.hid(-out * (HOME_STEP + s.own), 0.0);
    let placed = placed_on_the_mac(mac)?;
    mac.set_mac_posts_own_moves(s.posted);
    mac.gate(false, false);
    let rest = HOME_STEP / 2.0 + s.own;
    made_up_for(mac, own, -out * (rest - 0.05))?;
    let inside = |x: f64| (s.border.entry_x - x) * out;
    let (on, x, y) = mac.cursor_pos();
    if on != s.border.display || (inside(x) - if s.posted { 0.0 } else { rest }).abs() > 1.0 || (y - s.y).abs() > 1.0 {
        return Err(format!("came home on display {on} at ({x:.1}, {y:.1})"));
    }

    let start = Instant::now();
    let (mut after, mut at_us) = (None, 0);
    let (mut thrown, mut too_late) = (None, false);
    let (mut told, mut left_us) = (start, None);
    for n in 1..=REPORTS {
        pace(start + Duration::from_millis(u64::from(n)));
        // The carry comes with the fifth report, or with the displacement itself.
        too_late |= n <= s.in_report.max(5) && placed.elapsed() > Duration::from_millis(38);
        let (jx, jy) = if n == s.in_report { s.jump } else { (0.0, 0.0) };
        let (now_on, now_x, now_y) = mac.cursor_pos();
        if now_on != s.border.display {
            return Err(format!("the cursor is on display {now_on}"));
        }
        let steps = mac.standstill_repair_steps();
        let follows = s.follows_from.is_some_and(|from| n >= from);
        let (mut place, mut place_y) = (now_x, now_y);
        if follows {
            place -= out * s.unit;
            if s.holds {
                place = if out > 0.0 { (place + jx).min(s.border.entry_x) } else { (place + jx).max(s.border.entry_x) };
                place_y = (place_y + jy).clamp(0.0, 2.0 * s.border.park.1 - 1.0);
            }
        }
        if n == s.in_report {
            told = Instant::now();
        }
        mac.mac_report(s.border.display_left + place, place_y, jx - out * s.unit, jy, follows);
        if mac.standstill_repair_steps() > steps {
            // A move of the repair goes through the injector, and what the engine makes of it
            // comes right behind it: the next report waits for both.
            let (since, mut moved) = (Instant::now(), None);
            while !mac.is_grabbed()
                && since.elapsed() < Duration::from_millis(5)
                && moved.is_none_or(|at: Instant| at.elapsed() < Duration::from_millis(1))
            {
                if moved.is_none() && mac.cursor_pos().1 != place {
                    moved = Some(Instant::now());
                }
                std::hint::spin_loop();
            }
        }
        let (now_on, x, y) = mac.cursor_pos();
        if thrown.is_none() && !mac.is_grabbed() && now_on == s.border.display && inside(x).abs() < 0.01 {
            thrown = Some((x, y));
        }
        if s.posted && n == s.in_report {
            mac.set_mac_posts_own_moves(false);
        }
        if mac.is_grabbed() {
            (after, at_us) = (Some(n), micros(placed, Instant::now()));
            left_us = (n >= s.in_report).then(|| micros(told, Instant::now()));
            break;
        }
    }
    let (host, end_x, end_y) = row.rig.settle()?;
    let log = mac.return_row().ok_or("no row of the return")?;
    let first = first_step(&win.injected()[there..]);
    let gave_away = after.is_some() || host != 0;
    // With the repair the sum of the first five standing reports is carried, else one report
    // counts. A cursor that follows has gone inwards with those before it.
    let reports = match (s.follows_from.is_some(), s.repair) {
        (true, _) => f64::from(s.in_report),
        (false, true) => 5.0,
        (false, false) => 1.0,
    };
    // The engine measures from where the own travel leads, also if that is not applied yet.
    let expected = (s.jump.0.abs() - s.own - reports * s.unit).hypot(s.jump.1);
    let end = if host == 0 {
        format!("Mac, {:.1} inside at height {end_y:.0}, hand {:.1}", inside(end_x), s.ends_inside())
    } else {
        format!("{} ({end_x:.0}, {end_y:.0})", ["", "Windows right", "Windows left"][host])
    };
    let measured = MEASURED.iter().find(|(own, _)| *own == s.own && out < 0.0).map_or("-", |(_, steps)| *steps);
    let dash = |text: String| if gave_away { text } else { "-".into() };
    let border = thrown.map_or("-".into(), |(x, y)| format!("at the border at height {y:.0}: {}", at_the_border(row, s.border, x, y)));
    let error = if !gave_away {
        Some(inside(end_x) - s.ends_inside())
    } else if s.want == Outcome::Leaves && host == s.border.host {
        let landed = if out > 0.0 { end_x } else { WIN_W - 1.0 - end_x };
        Some(landed - (s.jump.0 * out - s.unit * f64::from(s.in_report) - rest))
    } else {
        None
    };
    Ok(Stood {
        gave_away,
        error,
        left_us,
        step: first.filter(|_| gave_away).map(|(dx, dy)| dx.hypot(dy)),
        misplaced: !gave_away && ((inside(end_x) - s.ends_inside()).abs() > 1.0 || (end_y - s.y).abs() > 1.0),
        carried: log.carried,
        too_late,
        line: format!(
            "{} | {} | {} | {} | {} | {} | {} | {} | {} | {measured} | {end} | {border}",
            if gave_away { "GIVEN AWAY" } else { "kept" },
            after.map_or("-".into(), |n| n.to_string()),
            after.map_or("-".into(), |_| format!("{:.1}", at_us as f64 / 1000.0)),
            log.stood,
            log.carried,
            log.repair_end.map_or("-", |e| e.as_str()),
            dash(first.map_or("none".into(), |(dx, dy)| format!("{:.0}, {dy:.0}", dx * out))),
            dash(first.map_or("none".into(), |(dx, dy)| format!("{:.0}", dx.hypot(dy)))),
            dash(format!("{expected:.0}")),
        ),
    })
}

const OWN_TRAVEL: [f64; 5] = [0.0, 10.0, 50.0, 100.0, 195.0];

/// The displacement of a return is the way from the park point to the entry point.
fn standing_plan(row: &Row, heights: &[f64], short: bool) -> Vec<(&'static str, Standing)> {
    let mut plan = Vec::new();
    // All rows, or one play of each kind (0, 50 and 195 units of own travel).
    let full = full_series();
    for border in row.borders {
        for &y in heights {
            let jump = (border.entry_x - border.park.0, y - border.park.1);
            for own in OWN_TRAVEL.into_iter().filter(|own| full || [0.0, 50.0, 195.0].contains(own)) {
                let base = Standing { border, y, own, unit: 3.0, jump, in_report: 3, follows_from: None, holds: false, posted: false, repair: true, want: Outcome::Keeps };
                for repair in [true, false] {
                    plan.push(("jump", Standing { repair, ..base }));
                    plan.push(("control, no jump", Standing { jump: (0.0, 0.0), repair, ..base }));
                    if y == 720.0 && border.out < 0.0 && !short {
                        for in_report in [1, 2, 4, 5, 6].into_iter().filter(|n| full || n % 5 == 1) {
                            plan.push(("jump", Standing { in_report, repair, ..base }));
                        }
                    }
                }
                if y == 720.0 && !short {
                    for repair in [true, false] {
                        let late = Standing { in_report: 1, follows_from: Some(2), posted: true, repair, ..base };
                        plan.push(("jump", late));
                        plan.push(("control, no jump", Standing { jump: (0.0, 0.0), ..late }));
                    }
                    // The cursor follows from the first report on.
                    for repair in [true, false] {
                        let follows = Standing { follows_from: Some(1), repair, ..base };
                        plan.push(("jump", follows));
                        plan.push(("jump, nobody has measured such a report", Standing { holds: true, want: Outcome::Open, ..follows }));
                    }
                    let back = (-jump.0, jump.1);
                    plan.push(("control, jump inwards", Standing { jump: back, ..base }));
                    let first = Standing { in_report: 1, ..base };
                    plan.push(("control, jump alone, then follows", Standing { follows_from: Some(2), ..first }));
                    plan.push(("control, 4 standing, then follows", Standing { follows_from: Some(5), ..first }));
                }
            }
            if y == 720.0 && !short && (full || border.out < 0.0) {
                let base = Standing {
                    border, y, own: 50.0, unit: 3.0, jump, in_report: 3, follows_from: None, holds: false,
                    posted: false, repair: true, want: Outcome::Keeps,
                };
                // A real stroke of a trackpad in one report, `inside` units after coming home.
                for size in [967.0, 1200.0] {
                    for inside in [9.0, 30.0] {
                        let jump = ((size + base.unit) * border.out, 0.0);
                        for repair in [true, false] {
                            let in_report = (inside / base.unit) as u32 + 1;
                            let stroke = Standing { own: 0.0, jump, in_report, follows_from: Some(1), holds: true, repair, ..base };
                            plan.push(("MUST CROSS, one real stroke", Standing { want: Outcome::Leaves, ..stroke }));
                            let stands = Standing { own: inside, jump, repair, want: Outcome::Open, ..base };
                            plan.push(("record, a real stroke while the cursor stands", stands));
                        }
                    }
                }
                for unit in [6.0, 9.0] {
                    plan.push(("jump", Standing { unit, ..base }));
                }
                for size in [600.0, 850.0, 1000.0, 1150.0, 1250.0].into_iter().filter(|_| full) {
                    plan.push(("jump of a chosen size", Standing { jump: (size * border.out, 0.0), ..base }));
                }
            }
        }
    }
    plan
}

#[test]
#[ignore = "directed, simulated: standing reports after a return, a displacement in one of them, the real standstill repair"]
fn standing_reports_with_a_displacement() {
    println!(
        "standing | row | cell | border | height | own travel | unit | jump | in report | repair | assumed | result | after \
         report | ms after the placement | stood | carried | repair end | first step out, down | its length | expected \
         | measured | ended | thrown to | verdict"
    );
    let (mut wrong, mut setup, mut not_judged, mut plays) = (Vec::new(), 0, 0, 0);
    let mut kinds: Vec<(String, [usize; 5])> = Vec::new();
    for (at, heights) in [(0, &[720.0, 100.0][..]), (1, &[1300.0][..]), (2, &[720.0][..])] {
        let row = match at {
            0 => Row::one_display(0),
            1 => Row::one_display(360),
            _ => Row::two_displays(),
        };
        for (what, s) in standing_plan(&row, heights, at == 2) {
            let cell = format!(
                "{} | {what} | {} | {} | {} | {} | {:.0}, {:.0} | {} | {}",
                row.name,
                s.border.name,
                s.y,
                s.own,
                s.unit,
                s.jump.0 * s.border.out,
                s.jump.1,
                s.in_report,
                if s.repair { "on" } else { "off" }
            );
            let cell = format!("{cell} | {}", s.assumes());
            let kind = s.kind(what);
            let at = kinds.iter().position(|(k, _)| *k == kind).unwrap_or_else(|| {
                kinds.push((kind, [0; 5]));
                kinds.len() - 1
            });
            plays += 1;
            match stand(&row, s) {
                Ok(play) => {
                    // Without a displacement the repair works as it always did.
                    let healthy = s.jump == (0.0, 0.0) && s.repair && s.follows_from.is_none();
                    let fault = match s.want {
                        Outcome::Open => None,
                        Outcome::Keeps if play.gave_away => Some("WRONG, given away"),
                        Outcome::Leaves if !play.gave_away => Some("WRONG, stayed"),
                        Outcome::Keeps if play.misplaced => Some("WRONG, misplaced"),
                        _ if healthy && play.carried != REPORTS - 4 => Some("WRONG, carried another number"),
                        _ => None,
                    };
                    let verdict = match (play.too_late, s.want, fault) {
                        (true, ..) => "not judged",
                        (_, Outcome::Open, _) => "open",
                        (_, _, Some(fault)) => fault,
                        _ => "right",
                    };
                    println!("standing | {cell} | {} | {verdict}", play.line);
                    let count = &mut kinds[at].1;
                    count[0] += 1;
                    count[1] += usize::from(!play.too_late && play.gave_away);
                    count[2] += usize::from(!play.too_late && play.misplaced);
                    count[3] += usize::from(play.too_late);
                    count[4] += usize::from(!play.too_late && fault.is_some());
                    not_judged += usize::from(play.too_late);
                    if fault.is_some() && !play.too_late {
                        wrong.push(format!("{cell} | {verdict}"));
                    }
                }
                Err(what) => {
                    setup += 1;
                    kinds[at].1[0] += 1;
                    kinds[at].1[4] += 1;
                    println!("standing | {cell} | setup: {what}");
                    wrong.push(format!("{cell} | setup: {what}"));
                }
            }
        }
        row.rig.stop();
    }
    for (kind, [plays, away, misplaced, late, failed]) in kinds {
        println!(
            "bench | standing, {kind} | {plays} | {failed} | {misplaced} | {away} given away, {late} not judged | order forced"
        );
    }
    println!("standing: {} of {plays} rows wrong, {setup} of them setup, {not_judged} not judged", wrong.len());
    assert!(not_judged * 10 <= plays, "{not_judged} of {plays} plays were too slow to be judged");
    assert!(wrong.is_empty(), "{} rows:\n{}", wrong.len(), wrong.join("\n"));
}

// ---- Controls that must cross: the hand comes home, goes in, and really leaves ----

/// How a cursor left.
struct Exit {
    /// The reports and the time that it took longer than the report that pushes over the border.
    reports: u32,
    us: i64,
    /// How much further beyond the border than the hand it landed.
    error: f64,
    line: String,
}

/// Reports of an ordinary hand: the time between two, and the units in one.
fn ordinary(hz: u32) -> (Duration, f64) {
    if hz == 1000 { (Duration::from_millis(1), 20.0) } else { (Duration::from_millis(8), 60.0) }
}

/// One real exit. The cursor comes home over `border`, the hand goes `inside` units in with
/// reports of 3, rests until `wait_ms` after the placement and then moves out, `hz` reports a
/// second, over the same border or over the `far` one. `Err` is what is wrong.
fn leave_again(row: &Row, border: Border, far: bool, inside: f64, wait_ms: u64, hz: u32) -> Result<Exit, String> {
    let mac = &row.rig.hosts[0].mock;
    mac.set_standstill_repair(true);
    let y = 720.0;
    row.wait_beyond(border, y)?;
    let own = mac.injected().len();
    mac.record_hand_overs();
    mac.hid(-border.out * HOME_STEP, 0.0);
    let placed = placed_on_the_mac(mac)?;
    made_up_for(mac, own, -border.out * (HOME_STEP / 2.0 - 0.05))?;
    let start = Instant::now();
    for n in 0..(inside / 3.0) as u64 {
        pace(start + Duration::from_millis(n));
        mac.hid(-border.out * 3.0, 0.0);
    }
    let to = if far { *row.borders.iter().find(|b| b.host != border.host).expect("two borders") } else { border };
    let win = &row.rig.hosts[to.host].mock;
    let there = win.injected().len();
    let (every, unit) = ordinary(hz);
    let start = (placed + Duration::from_millis(wait_ms)).max(Instant::now());
    let mut pushed: Option<(u32, Instant)> = None;
    let (mut x, mut left) = (mac.cursor_pos().1, None);
    for n in 0..400u32 {
        pace(start + every * n);
        x += to.out * unit;
        if (x - to.entry_x) * to.out > 0.0 {
            pushed.get_or_insert((n, Instant::now()));
        }
        mac.hid(to.out * unit, 0.0);
        let Some((first, at)) = pushed else { continue };
        let report = Instant::now();
        while !mac.is_grabbed() && report.elapsed() < every.mul_f64(0.8) {
            std::hint::spin_loop();
        }
        if mac.is_grabbed() {
            left = Some((n - first, micros(at, Instant::now())));
            break;
        }
        if n > first + 30 {
            break;
        }
    }
    let (host, end_x, end_y) = row.rig.settle()?;
    let Some((reports, us)) = left else {
        return Err(format!("never left, the cursor is on computer {host} at ({end_x:.1}, {end_y:.1})"));
    };
    if host != to.host {
        return Err(format!("left, but the cursor is on computer {host} at ({end_x:.1}, {end_y:.1})"));
    }
    let beyond = (x - to.entry_x) * to.out;
    let landed = if to.out > 0.0 { end_x } else { WIN_W - 1.0 - end_x };
    let step = first_step(&win.injected()[there..]).map_or(0.0, |(dx, dy)| dx.hypot(dy));
    let line = format!("{landed:.1} units beyond the border, the hand is {beyond:.1} beyond it, first step {step:.1}");
    Ok(Exit { reports, us, error: landed - beyond, line })
}

/// (over which border it comes and leaves, whether that is the far one, units in, ms, reports/s)
fn exits(row: &Row) -> Vec<(Border, bool, f64, u64, u32)> {
    let mut plan = Vec::new();
    for (border, far) in [(row.borders[0], false), (row.borders[1], false), (row.borders[1], true)] {
        for hz in [125, 1000] {
            for inside in [9.0, 30.0] {
                plan.extend([5, 20, 60, 120].map(|wait_ms| (border, far, inside, wait_ms, hz)));
            }
        }
    }
    plan
}

#[test]
#[ignore = "directed, simulated, control: a hand that really leaves right after a return must cross at once"]
fn a_real_exit_right_after_a_return_must_cross() {
    let row = Row::one_display(0);
    let mut wrong = Vec::new();
    println!("exit | came over | leaves over | units in | rest until ms | reports/s | reports late | us from the push to the grab | place");
    for plays in exits(&row).chunk_by(|a, b| (a.0.host, a.1, a.4) == (b.0.host, b.1, b.4)) {
        let (mut failed, mut misplaced, mut most, mut longest) = (0, 0, 0, 0);
        let (border, far, .., hz) = plays[0];
        for &(border, far, inside, wait_ms, hz) in plays {
            let over = if far { "the far border" } else { "the same border" };
            let cell = format!("{} | {over} | {inside} | {wait_ms} | {hz}", border.name);
            match leave_again(&row, border, far, inside, wait_ms, hz) {
                Ok(exit) => {
                    println!("exit | {cell} | {} | {} | {}", exit.reports, exit.us, exit.line);
                    (most, longest) = (exit.reports.max(most), exit.us.max(longest));
                    let off = exit.error.abs() > 1.5;
                    misplaced += usize::from(off);
                    if exit.reports > 1 || off {
                        failed += 1;
                        wrong.push(format!("{cell}: {} reports late, {}", exit.reports, exit.line));
                    }
                }
                Err(what) => {
                    println!("exit | {cell} | - | - | {what}");
                    failed += 1;
                    wrong.push(format!("{cell}: {what}"));
                }
            }
        }
        println!(
            "bench | MUST CROSS, {}{}, {hz} reports/s | {} | {failed} | {misplaced} | at most {most} reports and {longest} us late | order forced",
            border.name,
            if far { " to the far one" } else { "" },
            plays.len()
        );
    }
    row.rig.stop();
    assert!(wrong.is_empty(), "{} plays:\n{}", wrong.len(), wrong.join("\n"));
}

/// One real stroke of a trackpad outwards, which the system stops at the border.
#[derive(Clone, Copy)]
struct Stroke {
    border: Border,
    /// How the cursor got inside before it: travel made up for by our own moves, then `reports`
    /// of the hand, 3 units each. Without any, no report has shown our newest own place yet.
    own: f64,
    reports: u32,
    /// After the entry placement.
    wait_ms: u64,
    size: f64,
    /// Ordinary reports outwards behind it, 60 units each, 125 a second: a hand that means it
    /// goes on. 0: the stroke is a single report.
    follow: u32,
}

/// Send the stroke and what follows it with `send(units out, whether it is the stroke)`, until
/// the cursor leaves. Returns the reports after the stroke, the time since it and the travel.
fn stroke_out(mac: &MockHandle, size: f64, follow: u32, send: &dyn Fn(f64, bool)) -> Option<(u32, i64, f64)> {
    let (start, mut hand) = (Instant::now(), 0.0);
    for n in 0..=follow {
        pace(start + Duration::from_millis(8) * n);
        let step = if n == 0 { size } else { 60.0 };
        hand += step;
        send(step, n == 0);
        if mac.wait_for_grab(true, Duration::from_millis(6)) {
            return Some((n, micros(start, Instant::now()), hand));
        }
    }
    None
}

/// The cursor has to leave with the stroke itself. `None`: it stayed.
fn one_stroke(row: &Row, s: Stroke) -> Result<Option<Exit>, String> {
    let mac = &row.rig.hosts[0].mock;
    let out = s.border.out;
    mac.set_standstill_repair(true);
    row.wait_beyond(s.border, 720.0)?;
    let events = mac.injected().len();
    mac.record_hand_overs();
    mac.hid(-out * (HOME_STEP + s.own), 0.0);
    let placed = placed_on_the_mac(mac)?;
    made_up_for(mac, events, -out * (HOME_STEP / 2.0 + s.own - 0.05))?;
    for _ in 0..s.reports {
        mac.hid(-out * 3.0, 0.0);
    }
    if placed.elapsed() > Duration::from_millis(s.wait_ms) {
        return Err("setup: later than the stroke".into());
    }
    pace(placed + Duration::from_millis(s.wait_ms));
    let from = mac.cursor_pos().1;
    let left = stroke_out(mac, s.size, s.follow, &|units, _| {
        mac.hid(out * units, 0.0);
    });
    let (host, x, _) = row.rig.settle()?;
    let Some((reports, us, hand)) = left.filter(|_| host == s.border.host) else { return Ok(None) };
    let landed = if out > 0.0 { x } else { WIN_W - 1.0 - x };
    let beyond = hand - (s.border.entry_x - from) * out;
    Ok(Some(Exit { reports, us, error: landed - beyond, line: String::new() }))
}

/// The same while the cursor stands: `own` units in, two standing reports inwards, the stroke in
/// the third, and then either all goes on standing or the cursor follows the reports behind it.
fn stroke_while_standing(row: &Row, border: Border, own: f64, size: f64, follow: u32, follows: bool) -> Result<Option<Exit>, String> {
    let mac = &row.rig.hosts[0].mock;
    let out = border.out;
    mac.set_standstill_repair(true);
    row.wait_beyond(border, 720.0)?;
    let events = mac.injected().len();
    mac.record_hand_overs();
    mac.hid(-out * (HOME_STEP + own), 0.0);
    placed_on_the_mac(mac)?;
    made_up_for(mac, events, -out * (HOME_STEP / 2.0 + own - 0.05))?;
    let stands = |units: f64| {
        let (_, x, y) = mac.cursor_pos();
        mac.mac_report(border.display_left + x, y, out * units, 0.0, false);
    };
    let start = Instant::now();
    for n in 1..=2 {
        stands(-3.0);
        pace(start + Duration::from_millis(n));
    }
    let left = stroke_out(mac, size, follow, &|units, stroke| {
        if stroke || !follows {
            stands(units);
        } else {
            mac.hid(out * units, 0.0);
        }
    });
    let (host, x, _) = row.rig.settle()?;
    let Some((reports, us, hand)) = left.filter(|_| host == border.host) else { return Ok(None) };
    let landed = if out > 0.0 { x } else { WIN_W - 1.0 - x };
    Ok(Some(Exit { reports, us, error: landed - (hand - 6.0 - own - HOME_STEP / 2.0), line: String::new() }))
}

/// The strokes of the table on a Mac with one display, with the row of each.
fn strokes(row: &Row) -> Vec<(String, Stroke)> {
    let mut plan = Vec::new();
    // A large echo makes the old speed test accept even an abrupt reversal
    // as a jump. It must cross on the first report, without a second push.
    for border in row.borders {
        for size in [967., 1200., 1279.] {
            let cell = format!("MUST CROSS, {} after 195 in, single stroke of {size} at 5 ms", border.name);
            plan.push((cell, Stroke { border, own: 195., reports: 0, wait_ms: 5, size, follow: 0 }));
        }
    }
    for follow in [5, 0] {
        for (own, reports, shown) in [
            (9.0, 0, "no report since our newest own move"),
            (6.0, 1, "1 report since our newest own move"),
            (0.0, 3, "3 reports since our newest own move"),
        ] {
            for wait_ms in [4, 8, 12, 20, 60, 140] {
                for (border, size) in row.borders.into_iter().zip([967.0, 1200.0]) {
                    let behind = if follow == 0 { "A SINGLE REPORT" } else { "5 reports behind it" };
                    let cell = format!("MUST CROSS, a real stroke of 967 or 1200, 9 units in, {shown}, {behind}, {wait_ms} ms after the entry");
                    plan.push((cell, Stroke { border, own, reports, wait_ms, size, follow }));
                }
            }
        }
    }
    plan
}

/// A fast hand that goes on inwards after coming home, while our own travel is posted and not
/// applied. The jump comes when the hand's speed has not shown yet since the entry, or after our
/// own travel or one report of the hand has shown it.
fn fast_hand(row: &Row) -> Vec<(String, Standing)> {
    let mut plan = Vec::new();
    for unit in [3.0, 30.0, 60.0, 120.0] {
        for (own, in_report, evidence) in [
            (9.0, 1, "no evidence of its speed"),
            (3.0 * unit, 1, "own travel of 3 reports before"),
            (9.0, 2, "1 hand report before"),
        ] {
            for jumps in [true, false] {
                for border in row.borders {
                    let jump = if jumps { (border.entry_x - border.park.0, 720.0 - border.park.1) } else { (0.0, 0.0) };
                    let s = Standing {
                        border, y: 720.0, own, unit, jump, in_report, follows_from: Some(in_report + 1), holds: false, posted: true,
                        repair: true, want: Outcome::Keeps,
                    };
                    let what = if jumps { "jump" } else { "control, no jump" };
                    plan.push((format!("fast hand, {what}, own move posted, not applied, {unit} units a report inwards, {evidence}"), s));
                }
            }
        }
    }
    plan
}

/// The return to the second, smaller display: the way from its park point is short there.
fn small_display_jumps(row: &Row) -> Vec<(String, Standing)> {
    let border = row.borders[1];
    let y = 720.0;
    let jump = (border.entry_x - border.park.0, y - border.park.1);
    let mut plan = Vec::new();
    for in_report in 1..=5 {
        for own in [10.0, 50.0, 100.0, 195.0] {
            let s = Standing {
                border, y, own, unit: 3.0, jump, in_report, follows_from: None, holds: false, posted: false, repair: true,
                want: Outcome::Keeps,
            };
            plan.push((format!("smaller display, jump of {:.0}, place stands, in report {in_report}, own travel 10 to 195", jump.0.hypot(jump.1)), s));
        }
    }
    plan
}

/// Real reports there that are no jump, however near one they are in length.
fn small_display_strokes(row: &Row) -> Vec<(String, Stroke)> {
    let border = row.borders[1];
    let mut plan = Vec::new();
    for follow in [5, 0] {
        for (own, reports) in [(9.0, 0), (0.0, 3)] {
            for wait_ms in [4, 12, 60] {
                let behind = if follow == 0 { "A SINGLE REPORT" } else { "5 reports behind it" };
                let cell = format!("MUST CROSS, smaller display, a real report of 430, 9 units in, {reports} reports since our newest own move, {behind}");
                plan.push((cell, Stroke { border, own, reports, wait_ms, size: 430.0, follow }));
            }
        }
    }
    plan
}

// ---- A hard turn back at the entry border ----

/// The cursor has come home and is still at the border, so the place in a report cannot move
/// outwards. `wait_ms` later one real report of `size` units goes out, then ordinary ones.
#[derive(Clone, Copy)]
struct Turn {
    border: Border,
    size: f64,
    wait_ms: u64,
    hz: u32,
    /// The hand holds a button from before the big report on. That ends part 1 of the fix.
    button: bool,
}

struct Turned {
    /// The report that crosses (1 is the big one), and the time since the entry placement: the
    /// entry guard ends at a time, not at a report, and a bench that begins late sends fewer.
    report: u32,
    us: i64,
    /// How much further beyond the border than the hand it landed.
    error: f64,
    /// How far the Mac's own moves and the cursor went inwards: the hand never does.
    inwards: f64,
}

fn turn_back_hard(row: &Row, t: Turn) -> Result<Turned, String> {
    let mac = &row.rig.hosts[0].mock;
    let hold = |down| {
        mac.set_mac_button_held(down);
        mac.emit(CapturedEvent::Button { button: seam_proto::Button::Left, down });
    };
    mac.set_standstill_repair(true);
    row.wait_beyond(t.border, 720.0)?;
    let own = mac.injected().len();
    let out = t.border.out;
    mac.record_hand_overs();
    mac.hid(-out * HOME_STEP, 0.0);
    let placed = placed_on_the_mac(mac)?;
    made_up_for(mac, own, -out * (HOME_STEP / 2.0 - 0.05))?;
    if t.button {
        hold(true);
    }
    let own = mac.injected().len();
    let from = mac.cursor_pos().1;
    let (every, unit) = ordinary(t.hz);
    let start = placed + Duration::from_millis(t.wait_ms);
    if Instant::now() > start {
        return Err("setup: later than the turn".into());
    }
    let (mut hand, mut first, mut crossed, mut inwards) = (0.0, None, None, 0.0f64);
    for n in 0..500u32 {
        pace(start + every * n);
        let first = *first.get_or_insert_with(Instant::now);
        let step = if n == 0 { t.size } else { unit };
        hand += step;
        mac.hid(out * step, 0.0);
        let report = Instant::now();
        while !mac.is_grabbed() && report.elapsed() < every.mul_f64(0.8) {
            std::hint::spin_loop();
        }
        if mac.is_grabbed() {
            crossed = Some((n + 1, micros(placed, Instant::now())));
            break;
        }
        inwards = inwards.max((from - mac.cursor_pos().1) * out);
        if first.elapsed() > Duration::from_millis(500) {
            break;
        }
    }
    let ended = row.rig.settle();
    if t.button {
        hold(false);
    }
    let (host, end_x, end_y) = ended?;
    let moved: f64 = mac.injected()[own..]
        .iter()
        .map(|e| if let InjectedEvent::MoveRel { dx, .. } = e { (-dx * out).max(0.0) } else { 0.0 })
        .sum();
    let Some((report, us)) = crossed.filter(|_| host == t.border.host) else {
        return Err(format!("did not leave in 500 ms, the cursor is on computer {host} at ({end_x:.1}, {end_y:.1})"));
    };
    let landed = if out > 0.0 { end_x } else { WIN_W - 1.0 - end_x };
    let beyond = (hand - (t.border.entry_x - from) * out).min(WIN_W - 1.0);
    Ok(Turned { report, us, error: landed - beyond, inwards: inwards.max(moved) })
}

fn hard_turns(row: &Row) -> Vec<Turn> {
    let mut plan = Vec::new();
    for button in [false, true] {
        for hz in [125, 1000] {
            for size in [967.0, 1200.0] {
                for wait_ms in [10, 40, 100, 140] {
                    plan.push(Turn { border: row.borders[0], size, wait_ms, hz, button });
                }
            }
        }
    }
    plan.extend([10, 100].map(|wait_ms| Turn { border: row.borders[1], size: 967.0, wait_ms, hz: 1000, button: false }));
    plan
}

// ---- A hand report between our own placement and the moment the event tap sees it ----

/// What the one report between the two holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Between {
    TheJump,
    /// The control.
    OnlyTheHand,
    /// The displacement comes in the next one, right after the tap has seen the placement.
    OnlyTheHandAndTheJumpNext,
}

/// What the system has applied of our own moves at that moment, and so the place that the report
/// names. Which of these happens is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applied {
    /// The placement and the own travel: where the cursor is to be.
    All,
    /// The entry point.
    ThePlacement,
    /// The park point.
    Nothing,
}

/// Returns whether the cursor was given away, and else how much further inside than the hand put
/// it it stays.
fn before_the_tap_sees_it(row: &Row, border: Border, own: f64, between: Between, applied: Applied) -> Result<(bool, Option<f64>), String> {
    let mac = &row.rig.hosts[0].mock;
    let play = || {
        let out = border.out;
        mac.set_standstill_repair(true);
        row.wait_beyond(border, 720.0)?;
        let events = mac.injected().len();
        mac.record_hand_overs();
        mac.set_mac_sees_own_moves_late(true);
        mac.set_mac_posts_own_moves(applied == Applied::Nothing);
        mac.gate(false, applied == Applied::ThePlacement);
        mac.hid(-out * (HOME_STEP + own), 0.0);
        placed_on_the_mac(mac)?;
        mac.set_mac_posts_own_moves(applied != Applied::All);
        mac.gate(false, false);
        let rest = HOME_STEP / 2.0 + own;
        made_up_for(mac, events, -out * (rest - 0.05))?;
        let jump = border.entry_x - border.park.0;
        let report = |dx: f64| {
            let (_, x, y) = mac.cursor_pos();
            mac.mac_report(border.display_left + x, y, dx, 0.0, false);
        };
        let hand = -out * 3.0;
        report(if between == Between::TheJump { jump + hand } else { hand });
        mac.set_mac_posts_own_moves(false);
        mac.set_mac_sees_own_moves_late(false);
        if between == Between::OnlyTheHandAndTheJumpNext {
            report(jump + hand);
        }
        let start = Instant::now();
        for n in 1..=5 {
            pace(start + Duration::from_millis(n));
            if mac.is_grabbed() {
                break;
            }
            mac.hid(hand, 0.0);
        }
        let (host, x, _) = row.rig.settle()?;
        // The reports above stand, too few of them for the repair.
        Ok((host != 0, (host == 0).then_some((border.entry_x - x) * out - rest - 15.0)))
    };
    let result = play();
    mac.gate(false, false);
    mac.set_mac_posts_own_moves(false);
    mac.set_mac_sees_own_moves_late(false);
    result
}

// ---- The version before the fix and the one with it, in one build ----

/// One play: the row of the table, and what became of it.
struct Seen {
    cell: String,
    /// The hand means the cursor to leave; `None` in rows that are open.
    leaves: Option<bool>,
    left: bool,
    /// See [`Stood::error`] and [`Exit::error`].
    error: Option<f64>,
    left_us: Option<i64>,
    /// The report at which it left: 0 is the one that pushes over the border.
    reports: Option<u32>,
    inwards: f64,
    not_judged: bool,
    /// See [`Stood::step`].
    step: Option<f64>,
    setup: Option<String>,
}

impl Seen {
    fn wrong(&self, group: &str) -> bool {
        let bad_stroke = group == "strokes" && self.left
            && (self.reports != Some(0) || self.error.is_none_or(|error| !error.is_finite() || error.abs() > 1.));
        !self.not_judged
            && (bad_stroke || self.setup.is_some() || self.inwards > 0.5 || self.leaves.is_some_and(|leaves| leaves != self.left))
    }
}

/// The groups of the table, the ones that matter most first: each prints its rows when both
/// versions have played it. `SEAM_RETURN_ONLY` names those to play.
const GROUPS: [&str; 10] =
    ["standing", "exits", "strokes", "stands", "small", "between", "fast", "stale", "turns", "travel"];

/// Reports with an old place and no jump, the cells of the same names among the directed ones:
/// taking a jump out of a report cannot help there, so part 1 leaves them as they are.
fn stale_places(parts: u8) -> Vec<Seen> {
    let mut seen = Vec::new();
    let tip = || vec![stale(ENTRY_X, 1.0)];
    let cells: [(&str, &[f64], Vec<Shot>); 7] = [
        ("stale_tip_after_one_report_inwards", ONE_CLEARING, tip()),
        ("stale_tip_after_three_reports_inwards", THREE_CLEARING, tip()),
        ("stale_tip_control_inside_after_one", ONE_CLEARING, vec![shot(ENTRY_X - 8.0, 1.0)]),
        ("small_step_back", ALONE, vec![stale(1420.0, -1.0), after(1, stale(ENTRY_X, 1.0))]),
        ("small_step_back_control", ALONE, vec![stale(1432.0, -1.0), after(1, stale(ENTRY_X, 1.0))]),
        ("short_doubt", ALONE, vec![stale(1399.0, HAND), after(1, stale(ENTRY_X, 1.0))]),
        ("other_display_left_border", ALONE, vec![stale(-MAC_SECOND_LEFT, HAND)]),
    ];
    for third in [false, true] {
        let rig = mac_mac_windows(third, Link::Clean);
        for (name, lead, odd) in cells.iter().filter(|(name, ..)| name.starts_with("other_display") == third) {
            for repair in [true, false] {
                rig.hosts[0].mock.set_standstill_repair(repair);
                for at_ms in [1, 7] {
                    let kind = if name.contains("control") { "" } else { ", left open by part 1" };
                    let mut play = Seen {
                        cell: format!("stale place{kind}, {name}"),
                        leaves: Some(false), left: false, error: None, left_us: None, reports: None, inwards: 0.0,
                        not_judged: false, step: None, setup: None,
                    };
                    match come_home(&rig, PLAIN, lead, odd, at_ms) {
                        Ok((played, line)) => {
                            println!("play | {parts} | {} | {} | {line}", play.cell, played.end);
                            play.left = !played.kept;
                            play.step = (!played.kept).then_some(played.sent_first.abs());
                            play.not_judged = played.too_late;
                        }
                        Err(what) => play.setup = Some(what),
                    }
                    seen.push(play);
                }
            }
        }
        rig.stop();
    }
    seen
}

/// Every play of one group, with the parts that the rigs are built with.
fn play_group(name: &str, parts: u8) -> Vec<Seen> {
    let group = |wanted| name == wanted;
    PARTS.set(Some(parts));
    let started = Instant::now();
    let mut seen = Vec::new();
    let blank = |cell: String, leaves| Seen {
        cell, leaves, left: false, error: None, left_us: None, reports: None, inwards: 0.0, not_judged: false, step: None, setup: None,
    };
    // What a hand that means to leave came to; `None` stayed.
    let went = |play: Seen, result: Result<Option<Exit>, String>| match result {
        Ok(Some(exit)) => {
            Seen { left: true, error: Some(exit.error), left_us: Some(exit.us), reports: Some(exit.reports), ..play }
        }
        Ok(None) => play,
        Err(what) => Seen { setup: Some(what), ..play },
    };
    let from_stand = |stood: Stood, play: Seen| Seen {
        left: stood.gave_away,
        error: stood.error,
        left_us: stood.left_us,
        not_judged: stood.too_late,
        step: stood.step,
        ..play
    };
    if group("stale") {
        seen = stale_places(parts);
    }
    if group("small") {
        let row = Row::two_displays();
        for (cell, s) in small_display_jumps(&row) {
            let play = blank(cell, Some(false));
            seen.push(match stand(&row, s) {
                Ok(stood) => {
                    println!("play | {parts} | {} | {} | {}", play.cell, s.own, stood.line);
                    from_stand(stood, play)
                }
                Err(what) => Seen { setup: Some(what), ..play },
            });
        }
        for (cell, stroke) in small_display_strokes(&row) {
            seen.push(went(blank(cell, Some(true)), one_stroke(&row, stroke)));
        }
        row.rig.stop();
    }
    for (at, heights) in [(0, &[720.0, 100.0][..]), (2, &[720.0][..])] {
        if ["travel", "small", "stale"].contains(&name) || at != 0 && !group("standing") {
            continue;
        }
        let row = if at == 0 { Row::one_display(0) } else { Row::two_displays() };
        for (what, s) in standing_plan(&row, heights, at == 2).into_iter().filter(|_| group("standing")) {
            let leaves = match s.want {
                Outcome::Keeps => Some(false),
                Outcome::Leaves => Some(true),
                Outcome::Open => None,
            };
            let play = blank(s.kind(what), leaves);
            seen.push(match stand(&row, s) {
                Ok(stood) => {
                    println!("play | {parts} | {} | {} | {}", play.cell, s.own, stood.line);
                    from_stand(stood, play)
                }
                Err(what) => Seen { setup: Some(what), ..play },
            });
        }
        if at == 0 {
            for (border, far, inside, wait_ms, hz) in exits(&row).into_iter().filter(|_| group("exits")) {
                let to = if far { "to the far one" } else { "and back over it" };
                let play = blank(format!("MUST CROSS, a real exit, {} {to}, {hz} reports/s", border.name), Some(true));
                seen.push(match leave_again(&row, border, far, inside, wait_ms, hz) {
                    Ok(exit) => {
                        println!("play | {parts} | {} | {} | {}", play.cell, exit.reports, exit.line);
                        Seen { left: true, error: Some(exit.error), left_us: Some(exit.us), reports: Some(exit.reports), ..play }
                    }
                    Err(what) => Seen { setup: Some(what), ..play },
                });
            }
            for (cell, s) in fast_hand(&row).into_iter().filter(|_| group("fast")) {
                let play = blank(cell, Some(false));
                seen.push(match stand(&row, s) {
                    Ok(stood) => {
                        println!("play | {parts} | {} | {} | {}", play.cell, s.own, stood.line);
                        from_stand(stood, play)
                    }
                    Err(what) => Seen { setup: Some(what), ..play },
                });
            }
            for (cell, stroke) in strokes(&row).into_iter().filter(|_| group("strokes")) {
                seen.push(went(blank(cell, Some(true)), one_stroke(&row, stroke)));
            }
            for (own, size) in [(9.0, 967.0), (30.0, 967.0), (9.0, 1200.0), (30.0, 1200.0)] {
                for (follow, follows) in [(5, false), (5, true), (0, false)].into_iter().filter(|_| group("stands")) {
                    let behind = match (follow, follows) {
                        (0, _) => "A SINGLE REPORT",
                        (_, true) => "5 reports behind it that move the cursor",
                        (_, false) => "5 standing reports behind it",
                    };
                    let cell = format!("OPEN, a real stroke while the cursor stands, {behind}");
                    let play = stroke_while_standing(&row, row.borders[0], own, size, follow, follows);
                    seen.push(went(blank(cell, None), play));
                }
            }
            for between in [Between::TheJump, Between::OnlyTheHand, Between::OnlyTheHandAndTheJumpNext].into_iter().filter(|_| group("between")) {
                use Applied::{All, Nothing, ThePlacement};
                for (applied, own) in [All, ThePlacement, Nothing].into_iter().flat_map(|a| [(a, 0.0), (a, 50.0)]) {
                    for border in row.borders {
                        let play = blank(
                            format!(
                                "a report between our placement and the tap seeing it: {between:?}, applied so far: {applied:?}, own travel {own}{}",
                                if applied == ThePlacement && between == Between::TheJump {
                                    " (unproven on a real Mac; by the event order it should not occur)"
                                } else {
                                    ""
                                }
                            ),
                            Some(false),
                        );
                        seen.push(match before_the_tap_sees_it(&row, border, own, between, applied) {
                            Ok((left, error)) => Seen { left, error, ..play },
                            Err(what) => Seen { setup: Some(what), ..play },
                        });
                    }
                }
            }
            for t in hard_turns(&row).into_iter().filter(|_| group("turns")) {
                let play = blank(
                    format!(
                        "MUST CROSS, a hard turn at the border, {}, one report of {} after {} ms, then {} reports/s{}",
                        t.border.name,
                        t.size,
                        t.wait_ms,
                        t.hz,
                        if t.button { ", BUTTON HELD: disarms part 1" } else { "" }
                    ),
                    Some(true),
                );
                seen.push(match turn_back_hard(&row, t) {
                    Ok(turned) => Seen {
                        left: true,
                        error: Some(turned.error),
                        left_us: Some(turned.us),
                        reports: Some(turned.report - 1),
                        inwards: turned.inwards,
                        ..play
                    },
                    Err(what) => Seen { setup: Some(what), ..play },
                });
            }
        }
        row.rig.stop();
    }
    if group("travel") {
        let rig = mac_mac_windows(false, Link::Clean);
        for early in [0, 1, 3, 6] {
            // That this travel is lost is a fault of its own, which no part here takes away.
            let play = blank(format!("travel, {early} reports of 9 between the release and the placement"), Some(false));
            seen.push(match travel_lost(&rig, early) {
                Ok(lost) => Seen { error: Some(-lost), ..play },
                Err(what) => Seen { setup: Some(what), ..play },
            });
        }
        rig.stop();
    }
    println!("{name}, parts {parts}: {} plays in {:.0} s", seen.len(), started.elapsed().as_secs_f64());
    PARTS.set(None);
    seen
}

/// The value that is furthest from zero.
fn worst(values: impl Iterator<Item = f64>) -> Option<f64> {
    values.max_by(|a, b| a.abs().total_cmp(&b.abs()))
}

#[test]
#[ignore = "directed, simulated: every row without the return fix and with it, side by side"]
fn old_and_new_side_by_side() {
    let new = fix_parts_wanted();
    println!("versions: {}", std::env::var("SEAM_RETURN_VERSIONS").unwrap_or("not named".into()));
    let only = std::env::var("SEAM_RETURN_ONLY").unwrap_or(GROUPS.join(","));
    assert!(only.split(',').all(|name| GROUPS.contains(&name)), "groups are {GROUPS:?}");
    let mut wrong = Vec::new();
    for name in GROUPS.into_iter().filter(|name| only.split(',').any(|wanted| wanted == *name)) {
        compare(name, [play_group(name, 0), play_group(name, new)], new, &mut wrong);
    }
    assert!(wrong.is_empty(), "{} rows:\n{}", wrong.len(), wrong.join("\n"));
}

/// Print one line for each row of a group, without the fix / with its parts `new`.
fn compare(group: &str, runs: [Vec<Seen>; 2], new: u8, wrong: &mut Vec<String>) {
    let mut cells: Vec<&str> = Vec::new();
    for play in runs.iter().flatten() {
        if !cells.contains(&play.cell.as_str()) {
            cells.push(&play.cell);
        }
    }
    println!(
        "ab | row, parts 0 / {new} | plays | must | left | failed | worst end error, units | reports late | longest ms to the grab (hard turns: from the entry) \
         | inwards without the hand | longest first step on Windows | not judged"
    );
    for cell in cells {
        let sides = runs.each_ref().map(|run| run.iter().filter(|p| p.cell == cell).collect::<Vec<_>>());
        let both = |show: &dyn Fn(&[&Seen]) -> String| format!("{} / {}", show(&sides[0]), show(&sides[1]));
        let judged = |plays: &[&Seen]| plays.iter().filter(|p| !p.not_judged).count();
        let number = |v: Option<f64>| v.map_or("-".into(), |v| format!("{v:.1}"));
        println!(
            "ab | {cell} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}",
            both(&|p| p.len().to_string()),
            match sides[0].first().and_then(|p| p.leaves) {
                Some(true) => "leave",
                Some(false) => "stay",
                None => "open",
            },
            both(&|p| p.iter().filter(|p| !p.not_judged && p.left).count().to_string()),
            both(&|p| p.iter().filter(|p| p.wrong(group)).count().to_string()),
            both(&|p| number(worst(p.iter().filter_map(|p| p.error)))),
            both(&|p| p.iter().filter_map(|p| p.reports).max().map_or("-".into(), |n| n.to_string())),
            both(&|p| number(p.iter().filter_map(|p| p.left_us).max().map(|us| us as f64 / 1000.0))),
            both(&|p| number(worst(p.iter().map(|p| p.inwards)).filter(|v| *v > 0.0))),
            both(&|p| number(worst(p.iter().filter_map(|p| p.step)))),
            both(&|p| (p.len() - judged(p)).to_string()),
        );
        for (parts, side) in [0, new].iter().zip(&sides) {
            for what in side.iter().filter_map(|p| p.setup.as_ref()) {
                println!("ab, not played or not over | parts {parts} | {cell} | {what}");
            }
        }
        // A turn at the border leaves when the entry guard ends, 8 ms being one report at 125 a
        // second; everything else at the same report as before.
        let turn = cell.contains("a hard turn");
        let latest = |plays: &[&Seen]| {
            plays.iter().filter_map(|p| if turn { p.left_us } else { p.reports.map(i64::from) }).max().unwrap_or(0)
        };
        let allowed = if turn { 9_000 } else { 0 };
        let [old, with] = sides.each_ref().map(|plays| plays.iter().filter(|p| p.wrong(group)).count());
        let later = latest(&sides[1]) > latest(&sides[0]) + allowed;
        if with > old || later {
            println!(
                "worse with parts {new} | {cell} | {} | wrong {old} / {with} | reports late {} | ms {}",
                both(&|p| p.len().to_string()),
                both(&|p| p.iter().filter_map(|p| p.reports).max().map_or("-".into(), |n| n.to_string())),
                both(&|p| number(p.iter().filter_map(|p| p.left_us).max().map(|us| us as f64 / 1000.0))),
            );
        }
        if with > 0 {
            wrong.push(format!("{cell}: {with} plays wrong with the fix, {old} without"));
        } else if later {
            wrong.push(format!("{cell}: leaves later with the fix"));
        }
    }
}

// ---- 2. A stay on Windows without any displacement ----

/// The hand of [`stay_and_give_away`], a report every millisecond.
const STAY_UNIT: f64 = 2.5;

/// The hand drives the Windows cursor about 1000 units in 0.4 s, comes home and goes on
/// inwards. `odd_ms` after the placement a report still names the entry point, one unit
/// outwards. `there_and_back`: 500 units out and 500 back, all of it since the cursor entered
/// Windows; else 1000 units straight home, from a cursor that was brought there before.
/// `goes_on`: the hand moves on inwards for five reports after the give-away.
///
/// Returns the first step on Windows after the give-away if there was one, and the line.
fn stay_and_give_away(rig: &Rig, there_and_back: bool, odd_ms: u64, goes_on: bool) -> Result<(Option<f64>, String), String> {
    let (mac, win) = (&rig.hosts[0].mock, &rig.hosts[1].mock);
    mac.withhold_mac_jump(false);
    wait_at_the_windows_border(rig, ROW_Y)?;
    let mut stay = Vec::new();
    if there_and_back {
        // Home first: the stay begins with a new entry.
        mac.hid(-40.0, 0.0);
        std::thread::sleep(Duration::from_millis(250));
        let (0, ..) = rig.settle()? else { return Err("not on the Mac".into()) };
        mac.set_cursor_pos(2, 1430.0, ROW_Y);
        std::thread::sleep(Duration::from_millis(60));
        stay.extend([STAY_UNIT; 200]);
    } else {
        for _ in 0..40 {
            mac.hid(25.0, 0.0);
            pace(Instant::now() + Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(250));
        let (1, ..) = rig.settle()? else { return Err("not on Windows".into()) };
    }
    mac.record_hand_overs();
    let there = win.injected().len();
    let start = Instant::now();
    let mut n = 0u64;
    let mut hand = |dx: f64| {
        pace(start + Duration::from_millis(n));
        n += 1;
        mac.hid(dx, 0.0);
    };
    for dx in stay {
        hand(dx);
    }
    // Homewards until it is there, and on.
    let mut placed = None;
    let mut home = 0;
    while placed.is_none_or(|at: Instant| at.elapsed() < Duration::from_millis(odd_ms)) {
        hand(-STAY_UNIT);
        home += 1;
        if home > 1000 {
            return Err("the hand never came home".into());
        }
        // The first placement since the hand turned: the way out places nothing on the Mac.
        placed = placed.or_else(|| mac.hand_overs().iter().find(|(_, w)| *w == HandOver::Placed).map(|(at, _)| *at));
    }
    let placed = placed.expect("the loop ends with it");
    let inside = ENTRY_X - mac.cursor_pos().1;
    let stay_travel: f64 = win.injected()[there..]
        .iter()
        .map(|e| if let InjectedEvent::MoveRel { dx, .. } = e { dx.abs() } else { 0.0 })
        .sum();
    let on_windows = win.injected().len();
    // Nothing of a park displacement from here on: the reports after the give-away are the hand's.
    mac.withhold_mac_jump(true);
    mac.mac_report(MAC_SECOND_LEFT + ENTRY_X, ROW_Y, 1.0, 0.0, false);
    let odd_us = micros(placed, Instant::now());
    let left = mac.wait_for_grab(true, Duration::from_millis(20));
    let left_us = micros(placed, Instant::now());
    if goes_on {
        let from = Instant::now();
        for i in 1..=5 {
            pace(from + Duration::from_millis(i));
            mac.hid(-STAY_UNIT, 0.0);
        }
    }
    let settled = rig.settle();
    mac.forget_mac_jump();
    let (host, x, y) = settled?;
    let after = &win.injected()[on_windows..];
    let (first, all) = (first_step(after).map(|(dx, _)| dx), injected_x(after));
    let row = mac.return_row();
    let ended = ["Mac", "Windows"][host];
    let line = format!(
        "{} | {:.1} | {inside:.1} | {stay_travel:.0} | {} | {all:.2} | {} | {ended} ({x:.1}, {y:.1})",
        if left { format!("given away {:.1} ms after the placement", left_us as f64 / 1000.0) } else { "kept".into() },
        odd_us as f64 / 1000.0,
        first.map_or("none".into(), |dx| format!("{dx:.2}")),
        row.map_or("-".into(), |r| format!("{} of {}, carried {}", r.stood, r.reports, r.carried)),
    );
    Ok((left.then_some(first.unwrap_or(0.0)), line))
}

/// The largest `travel_max_units` that a computer has written down.
fn largest_gauge(dir: &std::path::Path) -> String {
    let text = std::fs::read_to_string(dir.join(input_gauges::FILE_NAME)).unwrap_or_default();
    let mut lines = text.lines();
    let Some(column) = lines.next().and_then(|names| names.split('\t').position(|n| n == "travel_max_units")) else {
        return "no gauge file".into();
    };
    let largest = lines.filter_map(|l| l.split('\t').nth(column)?.parse::<u32>().ok()).max();
    largest.map_or("no rows".into(), |n| n.to_string())
}

#[test]
#[ignore = "directed, simulated: our own bookkeeping of a stay on Windows, no displacement, a slow link"]
fn a_stay_on_windows_does_not_come_back_as_a_step() {
    let mut wrong = Vec::new();
    println!(
        "stay | link ms | way | odd report at ms | hand goes on | play | result | odd report came at ms | units inside \
         by then | travel of the stay | first step on Windows | all steps | stood | ended"
    );
    for delay in [5, 10, 20] {
        let rig = mac_mac_windows(false, Link::Delayed(delay));
        let (mut played, mut left, mut largest) = (0, 0, 0.0f64);
        for there_and_back in [true, false] {
            for odd_ms in [8, 14, 20] {
                for goes_on in [false, true] {
                    for n in 0..2 {
                        played += 1;
                        let way = if there_and_back { "500 out and back" } else { "1000 home" };
                        let cell = format!("{delay} | {way} | {odd_ms} | {goes_on} | {n}");
                        match stay_and_give_away(&rig, there_and_back, odd_ms, goes_on) {
                            Ok((step, line)) => {
                                println!("stay | {cell} | {line}");
                                left += usize::from(step.is_some());
                                largest = largest.max(step.map_or(0.0, f64::abs));
                                if step.is_some_and(|dx| dx.abs() > LARGE) {
                                    wrong.push(format!("{cell} | {line}"));
                                }
                            }
                            Err(what) => {
                                println!("stay | {cell} | setup: {what}");
                                wrong.push(format!("{cell} | setup: {what}"));
                            }
                        }
                    }
                }
            }
        }
        // The gauge is written once a second.
        std::thread::sleep(Duration::from_millis(1200));
        println!(
            "stay, link {delay} ms: {left} of {played} given away, largest first step {largest:.2}, largest \
             travel_max_units of the run {} (the way back to the start included, up to about 30)",
            largest_gauge(&rig.hosts[1].dir)
        );
        rig.stop();
    }
    assert!(wrong.is_empty(), "{} plays:\n{}", wrong.len(), wrong.join("\n"));
}

/// Which message of the old stay meets which of the new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// The Mac has made up for the rest of the stay before it gives the cursor away.
    EchoFirst,
    /// It gives the cursor away while its own placement, and all that Windows sent behind it,
    /// still wait.
    GrantFirst,
    /// The control stream is late, motion is on time: totals of the new stay overtake its grant
    /// and the remainder behind it.
    TotalsOvertake,
}

/// Units that Windows cuts off the last report of the stay: the hand has made that much more
/// than Windows could apply.
const CUT_OFF: f64 = 10.0;
/// Reports of the hand after the give-away, one unit outwards each.
const AFTERWARDS: u32 = 5;

/// A stay of 500 units out and 510 back, then a give-away by one unit outwards. Returns the
/// first step on Windows after it, in units, whether the totals of the new stay were there
/// before its grant, and the line.
fn forced_accounts(rig: &Rig, order: Order) -> Result<(f64, bool, String), String> {
    let (mac, win) = (&rig.hosts[0].mock, &rig.hosts[1].mock);
    wait_at_the_windows_border(rig, ROW_Y)?;
    // The stay begins with a new entry.
    mac.hid(-40.0, 0.0);
    std::thread::sleep(Duration::from_millis(250));
    let (0, ..) = rig.settle()? else { return Err("not on the Mac".into()) };
    mac.set_cursor_pos(2, 1400.0, ROW_Y);
    mac.hid(1.0, 0.0);
    mac.hid(48.0, 0.0);
    let (1, x, _) = rig.settle()? else { return Err("not on Windows".into()) };
    for step in [25.0, -25.0] {
        for _ in 0..20 {
            mac.hid(step, 0.0);
            pace(Instant::now() + Duration::from_millis(2));
        }
    }
    let (1, back, _) = rig.settle()? else { return Err("not on Windows any more".into()) };
    if (back - x).abs() > 1e-6 {
        return Err(format!("the stay ended at {back:.2}, it began at {x:.2}"));
    }
    let own = mac.injected().len();
    mac.record_hand_overs();
    mac.withhold_mac_jump(true);
    let waits = order == Order::GrantFirst;
    mac.gate(waits, waits);
    let play = || -> Result<(), String> {
        mac.hid(-x - CUT_OFF, 0.0);
        let came = |what: HandOver| {
            wait_until(Duration::from_secs(2), || mac.hand_overs().iter().any(|(_, w)| *w == what))
        };
        if !came(HandOver::Released) {
            return Err("the cursor did not come home".into());
        }
        if !waits
            && !(came(HandOver::Placed)
                && wait_until(Duration::from_secs(1), || -injected_x(&mac.injected()[own..]) >= CUT_OFF - 0.05))
        {
            return Err("the rest of the stay was not made up for".into());
        }
        // Nine units inwards end the entry guard, then the small reason.
        for i in 1..=3 {
            mac.mac_report(MAC_SECOND_LEFT + ENTRY_X - 3.0 * f64::from(i), ROW_Y, -3.0, 0.0, false);
        }
        std::thread::sleep(Duration::from_millis(5));
        Ok(())
    };
    let ready = play();
    let from = win.injected().len();
    if ready.is_ok() {
        mac.mac_report(MAC_SECOND_LEFT + ENTRY_X, ROW_Y, 1.0, 0.0, false);
    }
    let left = mac.wait_for_grab(true, Duration::from_millis(20));
    if left {
        for _ in 0..AFTERWARDS {
            mac.hid(1.0, 0.0);
        }
    }
    let sent = Instant::now();
    let arrived = left && wait_until(Duration::from_secs(1), || {
        win.injected()[from..].iter().any(|e| matches!(e, InjectedEvent::MoveAbs { .. }))
    });
    if waits {
        // The grant is on Windows before the Mac hears anything more of the old stay.
        std::thread::sleep(Duration::from_millis(20));
    }
    mac.gate(false, false);
    let settled = rig.settle();
    mac.forget_mac_jump();
    ready?;
    let (host, x, y) = settled?;
    if !left || !arrived {
        return Err(format!("not reached: the Mac kept the cursor, computer {host} at ({x:.1}, {y:.1})"));
    }
    let after = &win.injected()[from..];
    let first = first_step(after).map_or(0.0, |(dx, _)| dx);
    // Motion on this link is never held back, so what was sent 5 ms before the grant is applied
    // has been on Windows by then.
    let granted = win.injected_since(from).iter().find(|(_, e)| matches!(e, InjectedEvent::MoveAbs { .. })).map(|(at, _)| *at);
    let ahead_us = granted.map_or(0, |at| micros(sent, at));
    let line = format!(
        "{first:.2} | {:.2} | {} ({x:.1}, {y:.1}), grant applied {ahead_us} us after the last report",
        injected_x(after),
        ["Mac", "Windows"][host]
    );
    Ok((first, ahead_us > 5_000, line))
}

#[test]
#[ignore = "directed, simulated: the travel of an old stay and a give-away right after the return, in forced orders"]
fn the_travel_of_an_old_stay_does_not_come_back() {
    use Order::*;
    let mut wrong = Vec::new();
    let most = CUT_OFF + 1.0 + f64::from(AFTERWARDS);
    println!("accounts | order | play | first step on Windows | all steps | ended; at most {most} expected");
    for (link, orders) in
        [(Link::Clean, &[EchoFirst, GrantFirst][..]), (Link::MotionAhead, &[TotalsOvertake][..])]
    {
        let rig = mac_mac_windows(false, link);
        for &order in orders {
            let mut judged = 0;
            for n in 0..24 {
                let (line, fault) = match forced_accounts(&rig, order) {
                    Ok((_, false, line)) if order == TotalsOvertake => {
                        println!("accounts | {order:?} | {n} | {line} | not judged, nothing overtook the grant");
                        continue;
                    }
                    Ok((first, _, line)) => (line, first.abs() > most),
                    Err(what) => (format!("setup: {what}"), true),
                };
                println!("accounts | {order:?} | {n} | {line}");
                if fault {
                    wrong.push(format!("{order:?} | {n} | {line}"));
                }
                judged += 1;
                if judged == 4 {
                    break;
                }
            }
            if judged < 4 {
                wrong.push(format!("{order:?}: only {judged} plays to judge"));
            }
        }
        rig.stop();
    }
    assert!(wrong.is_empty(), "{} plays:\n{}", wrong.len(), wrong.join("\n"));
}
