//! A cursor that stands still while the hand moves, right after this computer got it back.
//!
//! Reported on real computers (2026-12-22): the cursor comes home to a Mac on a sharp move and
//! stays at the border until the hand stops altogether. The cause is not proven. What such a
//! standstill looks like to the event tap is known from other software that warps the cursor:
//! pointer reports keep arriving with the hand's delta, and all of them carry the same location.
//!
//! This module recognises exactly that, for a short time after a release of our own grab, and
//! says what to do about it: first associate mouse and cursor again, and if the reports still
//! stand, move the cursor by the hand's own deltas until the system follows by itself.
//!
//! Never while a mouse button is held: a program may pin a visible cursor during a drag (a knob
//! in a sound program, a 3D orbit), and its reports stand in just the same way.
//!
//! Pure logic with no OS calls, so the macOS backend and the simulated operating system of the
//! crossing bench in `seam-daemon` run the same code. Nothing here has run on a Mac.

/// A standstill is recognised only this long after the release (milliseconds).
pub const ARM_MS: u64 = 1000;

/// Whatever happens, the repair is over this long after the release (milliseconds).
pub const CARRY_LIMIT_MS: u64 = 2000;

/// Reports this soon after the release may still be located where the cursor was parked, unless
/// the entry placement was seen (milliseconds). The same time the injector allows for it.
pub const PLACEMENT_SETTLE_MS: u64 = 30;

/// This many successive hand reports with the very same location make a standstill.
pub const STANDING_REPORTS: u32 = 3;

/// After associating again, the cursor is carried from this standing report on.
pub const STANDING_AFTER_REASSOCIATION: u32 = 2;

/// Two locations this close on both axes are the same place (points).
const SAME_PLACE: f64 = 0.01;

/// A report whose delta is shorter than this on both axes says nothing: the system may keep a
/// part of a point to itself (points).
const MIN_HAND_DELTA: f64 = 1.0;

/// A cursor this close to the outside of every display, in the direction of the delta, stands
/// because the border holds it (points).
const BORDER_MARGIN: f64 = 1.5;

/// The first report that moves the cursor again may differ from its own delta by this much and
/// still be the hand alone (points). More: the system has made up for lost motion itself.
const FOLLOW_SLACK: f64 = 2.0;

/// How many successive reports may move the cursor otherwise than the hand says before the
/// repair gives up.
const UNCLEAR_REPORTS: u32 = 3;

/// How many places of the cursor are remembered. A report of the hand can be stamped with the
/// place from before the last moves of our own, which pass the tap before they take effect.
const KNOWN_PLACES: usize = 4;

pub(crate) fn same_place(a: (f64, f64), b: (f64, f64)) -> bool {
    (a.0 - b.0).abs() <= SAME_PLACE && (a.1 - b.1).abs() <= SAME_PLACE
}

/// The last few places where pointer events were located, oldest first. No allocation.
#[derive(Debug, Clone, Copy, Default)]
struct Places {
    at: [(f64, f64); KNOWN_PLACES],
    len: usize,
}

impl Places {
    const fn new() -> Self {
        Self { at: [(0.0, 0.0); KNOWN_PLACES], len: 0 }
    }

    fn known(&self) -> &[(f64, f64)] {
        &self.at[..self.len]
    }

    fn last(&self) -> Option<(f64, f64)> {
        self.known().last().copied()
    }

    fn remember(&mut self, at: (f64, f64)) {
        if self.last().is_some_and(|last| same_place(last, at)) {
            return;
        }
        if self.len == KNOWN_PLACES {
            self.at.copy_within(1.., 0);
            self.len -= 1;
        }
        self.at[self.len] = at;
        self.len += 1;
    }

    fn holds(&self, at: (f64, f64)) -> bool {
        self.known().iter().any(|place| same_place(*place, at))
    }

    /// Whether one of the places plus `(dx, dy)` is `at`: the hand alone moved the cursor.
    fn lead_to(&self, at: (f64, f64), dx: f64, dy: f64) -> bool {
        self.known().iter().any(|place| {
            (at.0 - place.0 - dx).abs() <= FOLLOW_SLACK && (at.1 - place.1 - dy).abs() <= FOLLOW_SLACK
        })
    }
}

/// A display in the coordinates the reports are located in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Rect {
    fn contains(&self, x: f64, y: f64) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }
}

/// What to do with one hand report.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// Nothing: the report is the system's.
    Pass,
    /// A standstill was recognised. Associate mouse and cursor again; the report is the system's.
    Reassociate,
    /// The cursor still stands. Move it by this much through the injector, in place of the
    /// report: the delta of this report and of the standing ones before it.
    Carry { dx: f64, dy: f64 },
    /// The cursor follows by itself again. The report is the system's; move the cursor by this
    /// much on top of it: the standing reports that nothing has applied.
    CatchUp { dx: f64, dy: f64 },
}

/// Why the repair ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The cursor follows the hand by itself.
    Followed,
    /// No standstill within [`ARM_MS`].
    Expired,
    /// Still carrying at [`CARRY_LIMIT_MS`].
    CarryLimit,
    /// This computer's devices were grabbed again.
    NewGrab,
    EmergencyRelease,
    /// The backend could not do what a step asked for, or chose not to.
    Refused,
    /// Several reports in a row moved the cursor, but not as the hand's delta says.
    Unclear,
    /// A mouse button was held: at the release, pressed after it, or a report was a drag.
    Button,
}

impl End {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Followed => "followed",
            Self::Expired => "expired",
            Self::CarryLimit => "carry_limit",
            Self::NewGrab => "new_grab",
            Self::EmergencyRelease => "emergency_release",
            Self::Refused => "refused",
            Self::Unclear => "unclear",
            Self::Button => "button",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Watching,
    Reassociated,
    Carrying,
}

/// See the module's comment. One per event tap, used by the tap's thread only.
#[derive(Debug, Clone)]
pub struct StandstillRepair {
    phase: Phase,
    armed_at_ms: u64,
    /// The entry placement was seen, or its settle time is over.
    placed: bool,
    /// Where the last pointer events of any kind were located.
    places: Places,
    standing: u32,
    /// Successive reports that moved the cursor, but not as the hand says.
    unclear: u32,
    /// The deltas of standing reports that nothing has applied.
    owed: (f64, f64),
    carried: u32,
    ended: Option<End>,
    /// For the row of this release: a standstill was recognised, and why the repair ended.
    recognised: bool,
    last_end: Option<End>,
}

impl Default for StandstillRepair {
    fn default() -> Self {
        Self::new()
    }
}

impl StandstillRepair {
    pub const fn new() -> Self {
        Self {
            phase: Phase::Idle,
            armed_at_ms: 0,
            placed: false,
            places: Places::new(),
            standing: 0,
            unclear: 0,
            owed: (0.0, 0.0),
            carried: 0,
            ended: None,
            recognised: false,
            last_end: None,
        }
    }

    /// A grab of our own was released at `released_at_ms`.
    pub fn arm(&mut self, released_at_ms: u64) {
        *self = Self::new();
        self.phase = Phase::Watching;
        self.armed_at_ms = released_at_ms;
    }

    /// `false`: every other call returns at once.
    #[inline]
    pub fn is_armed(&self) -> bool {
        self.phase != Phase::Idle
    }

    #[inline]
    pub fn is_carrying(&self) -> bool {
        self.phase == Phase::Carrying
    }

    /// How many reports were carried since the release.
    pub fn carried(&self) -> u32 {
        self.carried
    }

    /// End for good, until the next release.
    pub fn end(&mut self, why: End) {
        if self.is_armed() {
            self.phase = Phase::Idle;
            self.owed = (0.0, 0.0);
            self.ended = Some(why);
            self.last_end = Some(why);
        }
    }

    /// A mouse button is held: it was down at the release, it went down, or a report of the
    /// hand is a drag. A cursor that stands during a drag may be pinned by the program under
    /// it, so the repair is over for good, whatever it was doing. Call this in place of
    /// [`Self::on_hand_report`] for a drag report: no step may come out of one.
    pub fn on_button(&mut self) {
        self.end(End::Button);
    }

    /// Whether a standstill was recognised since the last release.
    pub fn was_recognised(&self) -> bool {
        self.recognised
    }

    /// Why the repair ended since the last release, if it has.
    pub fn end_reason(&self) -> Option<End> {
        self.last_end
    }

    /// Why the repair ended, once, for the trace.
    pub fn take_end(&mut self) -> Option<End> {
        self.ended.take()
    }

    /// A pointer event of our own went by, located at `at`: the entry placement, a replayed
    /// move or a carried one. The cursor is there now, or will be, and not by the system's doing.
    pub fn on_own_move(&mut self, at: (f64, f64)) {
        if self.is_armed() && at.0.is_finite() && at.1.is_finite() {
            self.placed = true;
            self.places.remember(at);
        }
    }

    /// A report of the hand: located at `at`, with the delta `(dx, dy)`.
    ///
    /// The report is one of three things. It **stands** when it is located at a place the
    /// cursor is known to have been in lately: the system did not move the cursor for it. The
    /// place of the last pointer event counts for recognising a standstill; an older one only
    /// says that the report was stamped before a move of our own took effect, which is still
    /// standing. It **follows** when it is located at none of those places and one of them plus
    /// its own delta leads there: the system moved the cursor as the hand says. Anything else
    /// is **unclear**: the cursor moved, but not as the hand says.
    pub fn on_hand_report(&mut self, at: (f64, f64), dx: f64, dy: f64, displays: &[Rect], now_ms: u64) -> Step {
        if !self.is_armed() {
            return Step::Pass;
        }
        if ![at.0, at.1, dx, dy].iter().all(|v| v.is_finite()) {
            self.end(End::Refused);
            return Step::Pass;
        }
        let age = now_ms.saturating_sub(self.armed_at_ms);
        if age > CARRY_LIMIT_MS {
            self.end(if self.is_carrying() { End::CarryLimit } else { End::Expired });
            return Step::Pass;
        }
        if !self.is_carrying() && age > ARM_MS {
            self.end(End::Expired);
            return Step::Pass;
        }
        if !self.placed {
            if age < PLACEMENT_SETTLE_MS {
                // May still be the park point. Neither a standstill nor a cursor that follows.
                self.places.remember(at);
                return Step::Pass;
            }
            self.placed = true;
        }
        let Some(last) = self.places.last() else {
            self.places.remember(at);
            return Step::Pass;
        };
        if dx == 0.0 && dy == 0.0 {
            self.places.remember(at);
            return Step::Pass;
        }
        let at_last = same_place(at, last);
        let known = at_last || self.places.holds(at);
        let follows = !known && self.places.lead_to(at, dx, dy);
        self.places.remember(at);

        if follows {
            // The system moved the cursor by this report alone: it follows by itself.
            let owed = self.owed;
            let recognised = self.phase != Phase::Watching;
            self.end(End::Followed);
            return if recognised && owed != (0.0, 0.0) {
                Step::CatchUp { dx: owed.0, dy: owed.1 }
            } else {
                Step::Pass
            };
        }
        if !known {
            // The system moved the cursor, by more or less than the hand did. Whatever stood
            // before may be part of that: nothing is owed, and this report is the system's.
            self.standing = 0;
            self.owed = (0.0, 0.0);
            self.unclear += 1;
            if self.unclear >= UNCLEAR_REPORTS {
                self.end(End::Unclear);
            }
            return Step::Pass;
        }
        self.unclear = 0;
        if !self.is_carrying() {
            if !at_last {
                // Stamped before a move of our own took effect, such as the entry placement.
                return Step::Pass;
            }
            if dx.abs() < MIN_HAND_DELTA && dy.abs() < MIN_HAND_DELTA {
                return Step::Pass;
            }
            if held_by_border(at, dx, dy, displays) {
                self.standing = 0;
                self.owed = (0.0, 0.0);
                return Step::Pass;
            }
        }
        self.owed.0 += dx;
        self.owed.1 += dy;
        self.standing += 1;
        match self.phase {
            Phase::Watching if self.standing >= STANDING_REPORTS => {
                self.phase = Phase::Reassociated;
                self.recognised = true;
                self.standing = 0;
                Step::Reassociate
            }
            Phase::Reassociated if self.standing >= STANDING_AFTER_REASSOCIATION => {
                self.phase = Phase::Carrying;
                self.carry()
            }
            Phase::Carrying => self.carry(),
            _ => Step::Pass,
        }
    }

    fn carry(&mut self) -> Step {
        let (dx, dy) = std::mem::take(&mut self.owed);
        self.carried += 1;
        Step::Carry { dx, dy }
    }
}

/// The cursor at `at` cannot go where `(dx, dy)` points on some axis: no display is there. With
/// no displays known, every cursor counts as held, so that nothing is ever recognised.
fn held_by_border(at: (f64, f64), dx: f64, dy: f64, displays: &[Rect]) -> bool {
    let inside = |x: f64, y: f64| displays.iter().any(|d| d.contains(x, y));
    (dx != 0.0 && !inside(at.0 + BORDER_MARGIN.copysign(dx), at.1))
        || (dy != 0.0 && !inside(at.0, at.1 + BORDER_MARGIN.copysign(dy)))
}

/// How long after a release its row watches the hand's reports (milliseconds).
pub const WATCH_MS: u64 = ARM_MS;

/// How the watch after a release ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchEnd {
    /// [`WATCH_MS`] passed and the repair was over.
    Time,
    NewGrab,
    EmergencyRelease,
}

impl WatchEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Time => "time",
            Self::NewGrab => "new_grab",
            Self::EmergencyRelease => "emergency",
        }
    }
}

/// One row of `cursor-return.tsv`: what the hand's reports did in the moments after this
/// computer got its cursor back. Numbers and fixed words only: no positions, no names.
/// Times are milliseconds after the release unless they say otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReturnRow {
    /// When the grab was released (Unix time, milliseconds).
    pub released_unix_ms: u64,
    /// From the last park warp to the release. Under 250: inside that warp's interval.
    pub warp_to_release_ms: Option<u64>,
    /// The system accepted the call that sets the suppression interval to zero.
    pub interval_cleared: Option<bool>,
    /// When the first pointer event of our own went by: the entry placement.
    pub placement_ms: Option<u64>,
    pub first_report_ms: Option<u64>,
    /// Hand reports in the watch.
    pub reports: u32,
    /// Of them, with a delta and the very location of the pointer event before.
    pub stood: u32,
    /// Of those, not counted by the repair: at a border, or shorter than a point.
    pub stood_unqualified: u32,
    /// The longest run of standing reports: how many, and from its first to its last.
    pub longest_run: u32,
    pub longest_run_ms: u64,
    pub last_stood_ms: Option<u64>,
    /// The longest time between two hand reports.
    pub longest_gap_ms: u64,
    /// The time between the first report that moved the cursor after standing ones and the
    /// report before it. Long: the cursor followed again only after the hand paused.
    pub gap_before_follow_ms: Option<u64>,
    pub recognised: bool,
    pub reassociated: Option<bool>,
    /// Reports the injector moved the cursor for.
    pub carried: u32,
    pub repair_end: Option<End>,
    /// Read when a standstill was recognised, and before every move the repair makes: `false`
    /// when any of those found the cursor hidden.
    pub cursor_visible: Option<bool>,
    pub watch_end: Option<WatchEnd>,
    pub watch_ms: u64,
}

impl ReturnRow {
    /// Column names, in row order. `-` stands for "did not happen" or "not read".
    pub const COLUMNS: [&'static str; 20] = [
        "unix_ms",
        "warp_to_release_ms",
        "interval_cleared",
        "placement_ms",
        "first_report_ms",
        "reports",
        "stood",
        "stood_unqualified",
        "longest_run",
        "longest_run_ms",
        "last_stood_ms",
        "longest_gap_ms",
        "gap_before_follow_ms",
        "recognised",
        "reassociated",
        "carried",
        "repair_end",
        "cursor_visible",
        "watch_end",
        "watch_ms",
    ];

    /// The row as one line of tab-separated values, without the line end.
    pub fn to_tsv(&self) -> String {
        let ms = |value: Option<u64>| value.map_or_else(|| "-".to_string(), |v| v.to_string());
        let flag = |value: Option<bool>| match value {
            Some(true) => "1",
            Some(false) => "0",
            None => "-",
        };
        [
            self.released_unix_ms.to_string(),
            ms(self.warp_to_release_ms),
            flag(self.interval_cleared).to_string(),
            ms(self.placement_ms),
            ms(self.first_report_ms),
            self.reports.to_string(),
            self.stood.to_string(),
            self.stood_unqualified.to_string(),
            self.longest_run.to_string(),
            self.longest_run_ms.to_string(),
            ms(self.last_stood_ms),
            self.longest_gap_ms.to_string(),
            ms(self.gap_before_follow_ms),
            flag(Some(self.recognised)).to_string(),
            flag(self.reassociated).to_string(),
            self.carried.to_string(),
            self.repair_end.map_or("-", End::as_str).to_string(),
            flag(self.cursor_visible).to_string(),
            self.watch_end.map_or("-", WatchEnd::as_str).to_string(),
            self.watch_ms.to_string(),
        ]
        .join("\t")
    }
}

/// Fills one [`ReturnRow`] per release. It watches whatever the repair does or does not do,
/// with its own count of standing reports. Plain fields only: nothing here allocates.
#[derive(Debug, Clone, Default)]
pub struct ReturnWatch {
    open: bool,
    opened_at_ms: u64,
    placed: bool,
    places: Places,
    last_report_ms: Option<u64>,
    run: u32,
    run_started_ms: u64,
    /// A mouse button was held since the release: what stands from then on is not counted.
    button: bool,
    row: ReturnRow,
}

impl ReturnWatch {
    pub const fn new() -> Self {
        Self {
            open: false,
            opened_at_ms: 0,
            placed: false,
            places: Places::new(),
            last_report_ms: None,
            run: 0,
            run_started_ms: 0,
            button: false,
            row: ReturnRow {
                released_unix_ms: 0,
                warp_to_release_ms: None,
                interval_cleared: None,
                placement_ms: None,
                first_report_ms: None,
                reports: 0,
                stood: 0,
                stood_unqualified: 0,
                longest_run: 0,
                longest_run_ms: 0,
                last_stood_ms: None,
                longest_gap_ms: 0,
                gap_before_follow_ms: None,
                recognised: false,
                reassociated: None,
                carried: 0,
                repair_end: None,
                cursor_visible: None,
                watch_end: None,
                watch_ms: 0,
            },
        }
    }

    /// A grab of our own was released at `released_at_ms` (the clock of the reports) and
    /// `released_unix_ms` (the clock of the row).
    pub fn open(
        &mut self,
        released_at_ms: u64,
        released_unix_ms: u64,
        warp_to_release_ms: Option<u64>,
        interval_cleared: Option<bool>,
    ) {
        *self = Self::new();
        self.open = true;
        self.opened_at_ms = released_at_ms;
        self.row.released_unix_ms = released_unix_ms;
        self.row.warp_to_release_ms = warp_to_release_ms;
        self.row.interval_cleared = interval_cleared;
    }

    /// `false`: every other call returns at once.
    #[inline]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// A pointer event of our own went by, located at `at`.
    pub fn on_own_move(&mut self, at: (f64, f64), now_ms: u64) {
        if self.open && at.0.is_finite() && at.1.is_finite() {
            self.placed = true;
            self.places.remember(at);
            self.row.placement_ms.get_or_insert(now_ms.saturating_sub(self.opened_at_ms));
        }
    }

    /// A mouse button is held, as [`StandstillRepair::on_button`] hears it. Reports are still
    /// counted, but none stands from here on: a program that pins the cursor during a drag
    /// must not make a healthy return look like a freeze.
    pub fn on_button(&mut self) {
        if self.open {
            self.button = true;
            self.run = 0;
        }
    }

    /// A report of the hand, as [`StandstillRepair::on_hand_report`] gets it; a drag report too.
    pub fn on_hand_report(&mut self, at: (f64, f64), dx: f64, dy: f64, displays: &[Rect], now_ms: u64) {
        if !self.open || ![at.0, at.1, dx, dy].iter().all(|v| v.is_finite()) {
            return;
        }
        let t = now_ms.saturating_sub(self.opened_at_ms);
        self.row.reports += 1;
        self.row.first_report_ms.get_or_insert(t);
        let gap = self.last_report_ms.replace(t).map(|last| t.saturating_sub(last));
        self.row.longest_gap_ms = self.row.longest_gap_ms.max(gap.unwrap_or(0));
        if self.button {
            self.places.remember(at);
            return;
        }
        if !self.placed {
            if t < PLACEMENT_SETTLE_MS {
                self.places.remember(at);
                return;
            }
            self.placed = true;
        }
        // As the repair: a report stands at any of the last places, also one from before a
        // move of our own took effect.
        let stands = self.places.holds(at);
        let first = self.places.last().is_none();
        self.places.remember(at);
        if first || (dx == 0.0 && dy == 0.0) {
            return;
        }
        if !stands {
            if self.run > 0 && self.row.gap_before_follow_ms.is_none() {
                self.row.gap_before_follow_ms = gap;
            }
            self.run = 0;
            return;
        }
        self.row.stood += 1;
        self.row.last_stood_ms = Some(t);
        if (dx.abs() < MIN_HAND_DELTA && dy.abs() < MIN_HAND_DELTA) || held_by_border(at, dx, dy, displays) {
            self.row.stood_unqualified += 1;
        }
        if self.run == 0 {
            self.run_started_ms = t;
        }
        self.run += 1;
        if self.run > self.row.longest_run {
            self.row.longest_run = self.run;
            self.row.longest_run_ms = t.saturating_sub(self.run_started_ms);
        }
    }

    /// A standstill was recognised: whether the cursor was visible, and whether mouse and
    /// cursor were associated again.
    pub fn note_recognition(&mut self, cursor_visible: bool, reassociated: bool) {
        if self.open {
            self.row.cursor_visible = Some(cursor_visible);
            self.row.reassociated = Some(reassociated);
        }
    }

    /// The cursor was found hidden before a move of the repair, which was not made then.
    pub fn note_hidden_cursor(&mut self) {
        if self.open {
            self.row.cursor_visible = Some(false);
        }
    }

    /// The watch has run its time and the repair is not at work any more.
    #[inline]
    pub fn is_due(&self, now_ms: u64, repair_armed: bool) -> bool {
        self.open && !repair_armed && now_ms.saturating_sub(self.opened_at_ms) >= WATCH_MS
    }

    /// Close the watch and hand over its row. `repair`: the repair of the same release.
    pub fn finish(&mut self, how: WatchEnd, now_ms: u64, repair: &StandstillRepair) -> Option<ReturnRow> {
        if !self.open {
            return None;
        }
        self.open = false;
        let mut row = self.row;
        row.recognised = repair.was_recognised();
        row.carried = repair.carried();
        row.repair_end = repair.end_reason();
        row.watch_end = Some(how);
        row.watch_ms = now_ms.saturating_sub(self.opened_at_ms);
        Some(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: [Rect; 1] = [Rect { x: 0.0, y: 0.0, w: 1440.0, h: 900.0 }];

    /// Released at 1000, placed at the left border.
    fn placed() -> StandstillRepair {
        let mut repair = StandstillRepair::new();
        repair.arm(1000);
        repair.on_own_move((0.0, 400.0));
        repair
    }

    #[test]
    fn a_cursor_that_follows_the_hand_ends_the_repair_at_the_first_report() {
        let mut repair = placed();
        assert_eq!(repair.on_hand_report((12.0, 400.0), 12.0, 0.0, &SCREEN, 1008), Step::Pass);
        assert!(!repair.is_armed());
        assert_eq!(repair.take_end(), Some(End::Followed));
        // For good: a standstill later is not ours to repair.
        for i in 0..10 {
            assert_eq!(repair.on_hand_report((12.0, 400.0), 9.0, 0.0, &SCREEN, 1016 + i * 8), Step::Pass);
        }
    }

    #[test]
    fn three_standing_reports_associate_again_and_two_more_start_the_carry() {
        let mut repair = placed();
        let at = (0.0, 400.0);
        assert_eq!(repair.on_hand_report(at, 10.0, 1.0, &SCREEN, 1008), Step::Pass);
        assert_eq!(repair.on_hand_report(at, 11.0, 0.0, &SCREEN, 1016), Step::Pass);
        assert_eq!(repair.on_hand_report(at, 12.0, 0.0, &SCREEN, 1024), Step::Reassociate);
        assert_eq!(repair.on_hand_report(at, 13.0, 0.0, &SCREEN, 1032), Step::Pass);
        // Everything the hand did while the cursor stood, in one move: nothing is lost.
        assert_eq!(repair.on_hand_report(at, 14.0, 0.0, &SCREEN, 1040), Step::Carry { dx: 60.0, dy: 1.0 });
        assert!(repair.is_carrying());
        // The carried move went by; the next report stands where it put the cursor.
        repair.on_own_move((60.0, 401.0));
        assert_eq!(repair.on_hand_report((60.0, 401.0), 15.0, 0.0, &SCREEN, 1048), Step::Carry { dx: 15.0, dy: 0.0 });
        // Or it arrives before the carried move does: carried as well, relative, once.
        assert_eq!(repair.on_hand_report((60.0, 401.0), 16.0, 0.0, &SCREEN, 1056), Step::Carry { dx: 16.0, dy: 0.0 });
        assert_eq!(repair.carried(), 3);
    }

    #[test]
    fn association_alone_can_cure_it_and_the_standing_reports_are_made_up_once() {
        let mut repair = placed();
        let at = (0.0, 400.0);
        for (i, dx) in [10.0, 11.0].into_iter().enumerate() {
            assert_eq!(repair.on_hand_report(at, dx, 0.0, &SCREEN, 1008 + i as u64 * 8), Step::Pass);
        }
        assert_eq!(repair.on_hand_report(at, 12.0, 0.0, &SCREEN, 1024), Step::Reassociate);
        // The system moves the cursor by this report alone: the three before it are still owed.
        assert_eq!(
            repair.on_hand_report((13.0, 400.0), 13.0, 0.0, &SCREEN, 1032),
            Step::CatchUp { dx: 33.0, dy: 0.0 }
        );
        assert_eq!(repair.take_end(), Some(End::Followed));
        assert_eq!(repair.on_hand_report((27.0, 400.0), 14.0, 0.0, &SCREEN, 1040), Step::Pass);
    }

    #[test]
    fn motion_is_never_applied_twice_when_the_system_catches_up() {
        // In the middle of the carry: the report moved the cursor itself, so it is not carried.
        let mut repair = placed();
        let at = (0.0, 400.0);
        for i in 0..4 {
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040), Step::Carry { dx: 50.0, dy: 0.0 });
        repair.on_own_move((50.0, 400.0));
        assert_eq!(repair.on_hand_report((60.0, 400.0), 10.0, 0.0, &SCREEN, 1048), Step::Pass);
        assert_eq!(repair.take_end(), Some(End::Followed));
        assert_eq!(repair.on_hand_report((60.0, 400.0), 10.0, 0.0, &SCREEN, 1056), Step::Pass);

        // The system makes up for the standing reports itself: nothing is added on top, not
        // now and not when the cursor follows the hand afterwards.
        let mut repair = placed();
        for i in 0..3 {
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        assert_eq!(repair.on_hand_report((40.0, 400.0), 10.0, 0.0, &SCREEN, 1032), Step::Pass);
        assert_eq!(repair.on_hand_report((50.0, 400.0), 10.0, 0.0, &SCREEN, 1040), Step::Pass);
        assert_eq!(repair.take_end(), Some(End::Followed));

        // A cursor that keeps moving otherwise than the hand says is not ours: over after three.
        let mut repair = placed();
        for i in 0..4 {
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        assert!(matches!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040), Step::Carry { .. }));
        for (i, x) in [300.0, 500.0, 700.0].into_iter().enumerate() {
            assert_eq!(repair.on_hand_report((x, 400.0), 10.0, 0.0, &SCREEN, 1048 + i as u64 * 8), Step::Pass);
        }
        assert_eq!(repair.take_end(), Some(End::Unclear));
    }

    #[test]
    fn a_border_a_zero_delta_and_the_park_point_are_not_a_standstill() {
        // Against the left border, pushing out: the border holds the cursor.
        let mut repair = placed();
        for i in 0..20 {
            assert_eq!(repair.on_hand_report((0.0, 400.0), -10.0, 0.0, &SCREEN, 1008 + i * 8), Step::Pass);
        }
        assert!(repair.is_armed() && !repair.is_carrying());

        // In a corner, and along a border with a push into it.
        let mut repair = StandstillRepair::new();
        repair.arm(1000);
        repair.on_own_move((1439.0, 899.0));
        for i in 0..20 {
            assert_eq!(repair.on_hand_report((1439.0, 899.0), 6.0, 9.0, &SCREEN, 1008 + i * 8), Step::Pass);
        }

        // A border run interrupts a count: two standing, one held, two standing.
        let mut repair = placed();
        let at = (0.0, 400.0);
        for (i, dx) in [10.0, 10.0, -10.0, 10.0, 10.0].into_iter().enumerate() {
            assert_eq!(repair.on_hand_report(at, dx, 0.0, &SCREEN, 1008 + i as u64 * 8), Step::Pass);
        }

        // No motion, and motion of a part of a point.
        let mut repair = placed();
        for i in 0..20 {
            assert_eq!(repair.on_hand_report(at, 0.0, 0.0, &SCREEN, 1008 + i * 8), Step::Pass);
            assert_eq!(repair.on_hand_report(at, 0.4, -0.3, &SCREEN, 1008 + i * 8), Step::Pass);
        }
        assert!(repair.is_armed());

        // The park point, before the placement: reports there neither stand nor follow.
        let mut repair = StandstillRepair::new();
        repair.arm(1000);
        for i in 0..3 {
            assert_eq!(repair.on_hand_report((720.0, 450.0), 10.0, 0.0, &SCREEN, 1002 + i * 8), Step::Pass);
        }
        assert!(repair.is_armed());
        repair.on_own_move((0.0, 400.0));
        assert_eq!(repair.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 1026), Step::Pass);
        assert_eq!(repair.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 1034), Step::Pass);
        assert_eq!(repair.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 1042), Step::Reassociate);

        // Displays unknown: nothing is ever recognised.
        let mut repair = placed();
        for i in 0..20 {
            assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &[], 1008 + i * 8), Step::Pass);
        }
    }

    #[test]
    fn a_placement_that_is_never_seen_is_taken_as_done_after_its_settle_time() {
        // The cursor stands at the park point and the placement never comes.
        let mut repair = StandstillRepair::new();
        repair.arm(1000);
        let park = (720.0, 450.0);
        assert_eq!(repair.on_hand_report(park, 10.0, 0.0, &SCREEN, 1010), Step::Pass);
        assert_eq!(repair.on_hand_report(park, 10.0, 0.0, &SCREEN, 1030), Step::Pass);
        assert_eq!(repair.on_hand_report(park, 10.0, 0.0, &SCREEN, 1038), Step::Pass);
        assert_eq!(repair.on_hand_report(park, 10.0, 0.0, &SCREEN, 1046), Step::Reassociate);

        // The cursor moves freely from the park point: over at the first report that counts.
        let mut repair = StandstillRepair::new();
        repair.arm(1000);
        assert_eq!(repair.on_hand_report((730.0, 450.0), 10.0, 0.0, &SCREEN, 1010), Step::Pass);
        assert_eq!(repair.on_hand_report((740.0, 450.0), 10.0, 0.0, &SCREEN, 1030), Step::Pass);
        assert_eq!(repair.take_end(), Some(End::Followed));
    }

    #[test]
    fn it_is_armed_for_a_second_and_carries_for_two_at_most() {
        let at = (0.0, 400.0);
        // A standstill that begins later than a second after the release is not ours.
        let mut repair = placed();
        assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1000 + ARM_MS + 1), Step::Pass);
        assert_eq!(repair.take_end(), Some(End::Expired));

        // A carry goes on past the second, and stops at the limit.
        let mut repair = placed();
        for i in 0..4 {
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        assert!(matches!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040), Step::Carry { .. }));
        assert!(matches!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1000 + ARM_MS + 500), Step::Carry { .. }));
        assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1000 + CARRY_LIMIT_MS + 1), Step::Pass);
        assert_eq!(repair.take_end(), Some(End::CarryLimit));
        assert!(!repair.is_armed());
    }

    #[test]
    fn a_new_grab_and_an_emergency_release_end_it_and_only_a_release_arms_it() {
        let at = (0.0, 400.0);
        let mut repair = StandstillRepair::new();
        // Never armed: nothing, whatever the reports say.
        for i in 0..10 {
            assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 8 * i), Step::Pass);
        }
        for why in [End::NewGrab, End::EmergencyRelease, End::Refused, End::Unclear, End::Button] {
            let mut repair = placed();
            for i in 0..4 {
                repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
            }
            assert!(matches!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040), Step::Carry { .. }));
            repair.end(why);
            assert_eq!(repair.take_end(), Some(why));
            assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1048), Step::Pass);
            // The next release starts over.
            repair.arm(5000);
            assert!(repair.is_armed() && !repair.is_carrying());
        }
        // Ending what is not armed leaves no trace line behind.
        repair.end(End::NewGrab);
        assert_eq!(repair.take_end(), None);
    }

    /// Plays reports through the repair and the watch as the event tap does. `stands_for`: how
    /// many reports the simulated system leaves the cursor standing; `cured_by_association`:
    /// it follows again as soon as mouse and cursor were associated.
    fn play(reports: u32, every_ms: u64, stands_for: u32, cured_by_association: bool, repair_on: bool) -> ReturnRow {
        let mut repair = StandstillRepair::new();
        let mut watch = ReturnWatch::new();
        if repair_on {
            repair.arm(1000);
        }
        watch.open(1000, 1_700_000_000_000, Some(120), Some(true));
        let mut cursor = (0.0, 400.0);
        repair.on_own_move(cursor);
        watch.on_own_move(cursor, 1004);
        let mut associated = false;
        let mut now = 1004;
        for i in 0..reports {
            now += every_ms;
            let standing = i < stands_for && !(cured_by_association && associated);
            if !standing {
                cursor.0 += 10.0;
            }
            watch.on_hand_report(cursor, 10.0, 0.0, &SCREEN, now);
            match repair.on_hand_report(cursor, 10.0, 0.0, &SCREEN, now) {
                Step::Reassociate => {
                    associated = true;
                    watch.note_recognition(true, true);
                }
                Step::Carry { dx, dy } | Step::CatchUp { dx, dy } => {
                    cursor = (cursor.0 + dx, cursor.1 + dy);
                    repair.on_own_move(cursor);
                    watch.on_own_move(cursor, now);
                }
                Step::Pass => {}
            }
        }
        assert!(!watch.is_due(1000 + WATCH_MS - 1, false));
        assert!(!watch.is_due(1000 + WATCH_MS, true), "the row waits for a repair at work");
        assert!(watch.is_due(1000 + WATCH_MS, false));
        let row = watch.finish(WatchEnd::Time, 1000 + WATCH_MS, &repair).unwrap();
        assert_eq!(watch.finish(WatchEnd::Time, 1000 + WATCH_MS, &repair), None, "one row per release");
        row
    }

    #[test]
    fn the_row_of_a_release_tells_a_healthy_return_from_each_kind_of_standstill() {
        // Healthy: nothing stood, the repair ended at the first report.
        let healthy = play(40, 8, 0, false, true);
        assert_eq!((healthy.reports, healthy.stood, healthy.longest_run), (40, 0, 0));
        assert_eq!((healthy.recognised, healthy.carried, healthy.repair_end), (false, 0, Some(End::Followed)));
        assert_eq!((healthy.placement_ms, healthy.first_report_ms), (Some(4), Some(12)));
        assert_eq!(healthy.gap_before_follow_ms, None);

        // Cured by associating again: three stood, then the cursor follows without a pause.
        let cured = play(40, 8, 40, true, true);
        assert_eq!((cured.stood, cured.longest_run, cured.longest_run_ms), (3, 3, 16));
        assert_eq!((cured.recognised, cured.reassociated, cured.carried), (true, Some(true), 0));
        assert_eq!((cured.repair_end, cured.gap_before_follow_ms), (Some(End::Followed), Some(8)));

        // Carried: every report stands (a carried one too, where the injector put the cursor).
        let carried = play(40, 8, 40, false, true);
        assert_eq!((carried.stood, carried.longest_run), (40, 40));
        assert_eq!((carried.recognised, carried.carried, carried.repair_end), (true, 36, None));
        assert_eq!(carried.last_stood_ms, Some(4 + 40 * 8));

        // The repair off, or a standstill it does not take: the row still counts what stood.
        let untouched = play(40, 8, 25, false, false);
        assert_eq!((untouched.stood, untouched.longest_run, untouched.longest_run_ms), (25, 25, 192));
        assert_eq!((untouched.recognised, untouched.carried, untouched.repair_end), (false, 0, None));
        assert_eq!(untouched.gap_before_follow_ms, Some(8));

        // A row is numbers, `-` and fixed lower-case words, one value per column.
        for row in [healthy, cured, carried, untouched] {
            let line = row.to_tsv();
            let cols: Vec<&str> = line.split('\t').collect();
            assert_eq!(cols.len(), ReturnRow::COLUMNS.len(), "{line}");
            assert!(
                cols.iter().all(|c| !c.is_empty()
                    && c.bytes().all(|b| b.is_ascii_digit() || b.is_ascii_lowercase() || b == b'_' || b == b'-')),
                "{line}"
            );
        }
        assert_eq!(
            healthy.to_tsv(),
            "1700000000000\t120\t1\t4\t12\t40\t0\t0\t0\t0\t-\t8\t-\t0\t-\t0\tfollowed\t-\ttime\t1000"
        );
    }

    #[test]
    fn the_row_shows_a_hand_that_paused_before_the_cursor_followed_and_what_did_not_qualify() {
        let repair = StandstillRepair::new();
        let mut watch = ReturnWatch::new();
        // Closed: nothing is counted and nothing comes out.
        watch.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 5);
        assert_eq!(watch.finish(WatchEnd::NewGrab, 10, &repair), None);

        watch.open(1000, 7, None, None);
        // Before the placement, at the park point: reports, but neither standing nor following.
        watch.on_hand_report((720.0, 450.0), 10.0, 0.0, &SCREEN, 1005);
        watch.on_hand_report((720.0, 450.0), 10.0, 0.0, &SCREEN, 1013);
        watch.on_own_move((0.0, 400.0), 1015);
        // Two that stand against the border, one of a part of a point, two that qualify.
        watch.on_hand_report((0.0, 400.0), -10.0, 0.0, &SCREEN, 1021);
        watch.on_hand_report((0.0, 400.0), -10.0, 0.0, &SCREEN, 1029);
        watch.on_hand_report((0.0, 400.0), 0.5, 0.0, &SCREEN, 1037);
        watch.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 1045);
        watch.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 1053);
        // The hand pauses for 300 ms, and then the cursor follows.
        watch.on_hand_report((10.0, 400.0), 10.0, 0.0, &SCREEN, 1353);
        watch.on_hand_report((20.0, 400.0), 10.0, 0.0, &SCREEN, 1361);
        let row = watch.finish(WatchEnd::NewGrab, 1400, &repair).unwrap();
        assert_eq!((row.reports, row.stood, row.stood_unqualified), (9, 5, 3));
        assert_eq!((row.longest_run, row.longest_run_ms, row.last_stood_ms), (5, 32, Some(53)));
        assert_eq!((row.longest_gap_ms, row.gap_before_follow_ms), (300, Some(300)));
        assert_eq!((row.placement_ms, row.first_report_ms), (Some(15), Some(5)));
        assert_eq!((row.watch_end, row.watch_ms), (Some(WatchEnd::NewGrab), 400));
        assert_eq!((row.cursor_visible, row.reassociated, row.repair_end), (None, None, None));
    }

    #[test]
    fn a_carried_cursor_goes_on_into_a_border_and_a_second_display_is_no_border() {
        // Carrying: the injector clamps and the engine checks the edge, so the carry goes on.
        let mut repair = placed();
        let at = (0.0, 400.0);
        for i in 0..4 {
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        assert!(matches!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040), Step::Carry { .. }));
        assert_eq!(repair.on_hand_report(at, -80.0, 0.0, &SCREEN, 1048), Step::Carry { dx: -80.0, dy: 0.0 });

        // Standing at the line between two displays of this computer is a standstill.
        let two = [SCREEN[0], Rect { x: -1920.0, y: 0.0, w: 1920.0, h: 1080.0 }];
        let mut repair = placed();
        assert_eq!(repair.on_hand_report(at, -10.0, 0.0, &two, 1008), Step::Pass);
        assert_eq!(repair.on_hand_report(at, -10.0, 0.0, &two, 1016), Step::Pass);
        assert_eq!(repair.on_hand_report(at, -10.0, 0.0, &two, 1024), Step::Reassociate);
    }

    /// A steady hand whose reports are each stamped with the place from before the last one
    /// or two carried moves. An older place plus the report's delta is then exactly a newer
    /// place, and must not pass for a cursor that follows: the report is at a known place.
    #[test]
    fn reports_stamped_one_or_two_carried_moves_late_are_carried_at_a_steady_speed() {
        let mut repair = placed();
        let mut watch = ReturnWatch::new();
        watch.open(1000, 0, None, None);
        watch.on_own_move((0.0, 400.0), 1000);
        let at = (0.0, 400.0);
        for i in 0..4 {
            watch.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        watch.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040);
        assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040), Step::Carry { dx: 50.0, dy: 0.0 });
        // Where the carried moves put the cursor, and where each report says it is.
        let mut cursor = 50.0;
        let mut stamps = vec![0.0, 0.0];
        for i in 0..30u64 {
            repair.on_own_move((cursor, 400.0));
            watch.on_own_move((cursor, 400.0), 1041 + i * 8);
            stamps.push(cursor);
            let late = stamps[stamps.len() - 1 - (i as usize % 3).min(2)];
            watch.on_hand_report((late, 400.0), 10.0, 0.0, &SCREEN, 1048 + i * 8);
            assert_eq!(
                repair.on_hand_report((late, 400.0), 10.0, 0.0, &SCREEN, 1048 + i * 8),
                Step::Carry { dx: 10.0, dy: 0.0 },
                "report {i}, stamped at {late} with the cursor at {cursor}"
            );
            cursor += 10.0;
        }
        // Then the system moves the cursor itself, from where it really is: over, not carried.
        repair.on_own_move((cursor, 400.0));
        assert_eq!(repair.on_hand_report((cursor + 10.0, 400.0), 10.0, 0.0, &SCREEN, 1300), Step::Pass);
        assert_eq!(repair.take_end(), Some(End::Followed));
        // The row counts the late reports as standing too: one run, no early "followed".
        let row = watch.finish(WatchEnd::Time, 2100, &repair).unwrap();
        assert_eq!((row.reports, row.stood, row.longest_run, row.carried), (35, 35, 35, 31));
    }

    /// Reports that stand at `at`, 8 ms apart from 1008 on, until the repair is in the wanted
    /// state: watching (0 reports), associated again (3) or carrying (5).
    fn standing(reports: u64) -> StandstillRepair {
        let mut repair = placed();
        for i in 0..reports {
            repair.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        repair
    }

    #[test]
    fn a_held_button_ends_the_repair_for_good_whatever_it_was_doing() {
        let at = (0.0, 400.0);
        // Watching, one report short of recognition, associated again, and carrying.
        for before in [0, 2, 3, 5] {
            let mut repair = standing(before);
            assert!(repair.is_armed(), "after {before} reports");
            assert_eq!(repair.is_carrying(), before == 5);
            let carried = repair.carried();
            repair.on_button();
            assert!(!repair.is_armed() && !repair.is_carrying(), "after {before} reports");
            assert_eq!(repair.take_end(), Some(End::Button));
            assert_eq!(repair.end_reason(), Some(End::Button));
            // The program under the cursor pins it for the rest of the drag, and after the
            // button is up again the cursor is still not ours: nothing, to the end.
            for i in 0..40 {
                let step = repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1100 + i * 8);
                assert_eq!(step, Step::Pass, "after {before} reports, report {i} of the drag");
            }
            // Nor is what stood before the button made up when the cursor follows again.
            assert_eq!(repair.on_hand_report((10.0, 400.0), 10.0, 0.0, &SCREEN, 1500), Step::Pass);
            assert_eq!(repair.carried(), carried);
        }
        assert_eq!(End::Button.as_str(), "button");
    }

    #[test]
    fn a_release_with_a_button_already_held_leads_to_no_repair() {
        let mut repair = StandstillRepair::new();
        repair.arm(1000);
        repair.on_button();
        repair.on_own_move((0.0, 400.0));
        for i in 0..40 {
            assert_eq!(repair.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 1008 + i * 8), Step::Pass);
        }
        assert_eq!((repair.was_recognised(), repair.carried()), (false, 0));
        assert_eq!(repair.end_reason(), Some(End::Button));
        // A button before any release arms nothing and leaves no trace line.
        let mut repair = StandstillRepair::new();
        repair.on_button();
        assert_eq!((repair.is_armed(), repair.take_end()), (false, None));
        // The next release starts over.
        repair.arm(5000);
        repair.on_own_move((0.0, 400.0));
        for i in 0..2 {
            assert_eq!(repair.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 5008 + i * 8), Step::Pass);
        }
        assert_eq!(repair.on_hand_report((0.0, 400.0), 10.0, 0.0, &SCREEN, 5024), Step::Reassociate);
    }

    /// A program pins a visible cursor during a drag: every report stands. The row of that
    /// release is still written, says why the repair ended, and does not read as a freeze.
    #[test]
    fn the_row_of_a_drag_with_a_pinned_cursor_is_written_and_is_no_freeze() {
        let mut repair = placed();
        let mut watch = ReturnWatch::new();
        watch.open(1000, 7, None, Some(true));
        let at = (0.0, 400.0);
        watch.on_own_move(at, 1004);
        // Two reports stand before the button goes down: they are counted as they were.
        for i in 0..2 {
            watch.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
            assert_eq!(repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8), Step::Pass);
        }
        repair.on_button();
        watch.on_button();
        for i in 0..60 {
            // As the tap does with a drag report: the watch sees it, the repair hears "button".
            watch.on_hand_report(at, 10.0, 0.0, &SCREEN, 1024 + i * 8);
            repair.on_button();
        }
        assert!(watch.is_due(1000 + WATCH_MS, repair.is_armed()), "the row does not wait for the drag");
        let row = watch.finish(WatchEnd::Time, 1000 + WATCH_MS, &repair).unwrap();
        assert_eq!((row.reports, row.stood, row.longest_run, row.last_stood_ms), (62, 2, 2, Some(16)));
        assert_eq!((row.recognised, row.carried, row.repair_end), (false, 0, Some(End::Button)));
        assert_eq!((row.cursor_visible, row.reassociated), (None, None));
        assert_eq!(row.to_tsv().split('\t').nth(16), Some("button"));

        // A cursor found hidden before a move of the repair shows in the row of that release.
        let mut watch = ReturnWatch::new();
        watch.note_hidden_cursor();
        watch.open(1000, 7, None, None);
        watch.note_recognition(true, true);
        watch.note_hidden_cursor();
        let mut repair = standing(5);
        repair.end(End::Refused);
        let row = watch.finish(WatchEnd::Time, 2000, &repair).unwrap();
        assert_eq!((row.cursor_visible, row.reassociated, row.repair_end), (Some(false), Some(true), Some(End::Refused)));
    }

    #[test]
    fn review_in_flight_hand_report_after_own_carry_must_not_end_repair() {
        // Carrying: first Carry posts own_move(60, 400) which passes the HID tap before
        // WindowServer commits it to the next already-queued HID report still stamped at (0, 400).
        // That stale location has moved = (-60, 0) against dx = +15 and must not end the carry.
        let mut repair = placed();
        let at = (0.0, 400.0);
        for i in 0..4 {
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1008 + i * 8);
        }
        assert_eq!(
            repair.on_hand_report(at, 10.0, 0.0, &SCREEN, 1040),
            Step::Carry { dx: 50.0, dy: 0.0 }
        );
        repair.on_own_move((50.0, 400.0));
        let next = repair.on_hand_report((0.0, 400.0), 15.0, 0.0, &SCREEN, 1048);
        assert_eq!(next, Step::Carry { dx: 15.0, dy: 0.0 });
        assert!(repair.is_carrying());
    }
}
