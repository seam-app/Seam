//! The pointer event that follows a cursor warp.
//!
//! While another computer holds the cursor, macOS keeps this computer's hidden cursor parked:
//! `CGWarpMouseCursorPosition` moves it to the park point at the very moment the cursor crosses
//! away. The warp itself produces no event, but the displacement of the warp is added to the
//! delta of the next pointer event, on top of whatever the hand did in that event. Forwarded as
//! it is, that event throws the cursor on the other computer back by the distance from the
//! crossed edge to the park point.
//!
//! Until 0.8.3 the event was recognised only when it matched the warp displacement to within
//! four points, that is when the hand was nearly still, and it was dropped whole. During a fast
//! crossing the hand adds tens or hundreds of points to it, so it passed as real motion. This
//! module takes the displacement out of the event instead and keeps the hand's part.
//!
//! Pure logic with no OS calls, so the macOS backend and the simulated operating system of the
//! crossing bench in `seam-daemon` run the same code.

use std::sync::atomic::{AtomicU64, Ordering, Ordering::Relaxed};

/// The diagnostic writer establishes the clock. A capture callback never
/// initializes it, takes a lock or samples a settings file.
static CLOCK: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
static GAPS: CaptureGaps = CaptureGaps {
    active: AtomicU64::new(0),
    reported: AtomicU64::new(0),
    last: AtomicU64::new(0),
    longest: AtomicU64::new(0),
    long: AtomicU64::new(0),
    reports: AtomicU64::new(0),
};

#[derive(Default)]
struct CaptureGaps {
    active: AtomicU64,
    reported: AtomicU64,
    last: AtomicU64,
    longest: AtomicU64,
    long: AtomicU64,
    reports: AtomicU64,
}

impl CaptureGaps {
    #[cfg(any(test, windows, target_os = "macos"))]
    fn begin(&self, generation: u64) {
        self.reported.store(0, Relaxed);
        self.active.store(generation, Ordering::Release);
    }

    #[cfg(any(test, windows, target_os = "macos"))]
    fn observe_for(&self, generation: u64, now: u64) {
        if generation == 0 || self.active.load(Ordering::Acquire) != generation {
            return;
        }
        // One callback thread owns the timestamp. If release races the write below,
        // the old tag cannot open a gap on a released or newly grabbed cursor.
        let last = self.last.swap(now, Relaxed);
        let previous = self.reported.swap(generation, Ordering::Release);
        self.reports.fetch_add(1, Relaxed);
        if previous == generation {
            let gap = now.saturating_sub(last);
            self.longest.fetch_max(gap + 1, Relaxed);
            if gap > 250_000 { self.long.fetch_add(1, Relaxed); }
        }
    }

    #[cfg(any(test, windows, target_os = "macos"))]
    fn reset(&self) { self.active.store(0, Ordering::Release); }

    fn take(&self, now: u64) -> [i64; 4] {
        let generation = self.reported.load(Ordering::Acquire);
        let last = self.last.load(Relaxed);
        let live = generation != 0 && self.active.load(Ordering::Acquire) == generation;
        [
            self.longest.swap(0, Relaxed) as i64 - 1,
            self.long.swap(0, Relaxed) as i64,
            if live { now.saturating_sub(last) as i64 } else { -1 },
            self.reports.swap(0, Relaxed) as i64,
        ]
    }
}

pub fn start_gap_clock() { CLOCK.get_or_init(std::time::Instant::now); }

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn begin_gap(generation: u64) { GAPS.begin(generation); }

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn end_gap() { GAPS.reset(); }

#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn grabbed_move(generation: u64, at: std::time::Instant) {
    if let Some(base) = CLOCK.get() {
        GAPS.observe_for(generation, at.saturating_duration_since(*base).as_micros() as u64 + 1);
    }
}

pub fn take_capture_gaps() -> [i64; 4] {
    GAPS.take(CLOCK.get().map_or(0, |base| base.elapsed().as_micros() as u64 + 1))
}

/// One system cursor and tap per process. Only the diagnostics thread drains these counters.
/// Each update belongs to exactly one sample, even if the drain races a callback.
#[derive(Default)]
pub struct TapGauges {
    reports: AtomicU64,
    drift: AtomicU64,
    other: AtomicU64,
    corrected: AtomicU64,
    dropped: AtomicU64,
    gap_us: AtomicU64,
    callback_us: AtomicU64,
    repark_us: AtomicU64,
}

#[cfg(target_os = "macos")]
pub(crate) static TAP: TapGauges = TapGauges {
    reports: AtomicU64::new(0),
    drift: AtomicU64::new(0),
    other: AtomicU64::new(0),
    corrected: AtomicU64::new(0),
    dropped: AtomicU64::new(0),
    gap_us: AtomicU64::new(0),
    callback_us: AtomicU64::new(0),
    repark_us: AtomicU64::new(0),
};

impl TapGauges {
    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn report(&self, verdict: GrabbedMove, gap_us: u64) {
        self.reports.fetch_add(1, Relaxed);
        match verdict {
            GrabbedMove::Drop => { self.dropped.fetch_add(1, Relaxed); }
            GrabbedMove::Corrected { .. } => { self.corrected.fetch_add(1, Relaxed); }
            GrabbedMove::Hand { .. } => {}
        }
        // Longer gaps can simply be a resting hand.
        if gap_us <= 250_000 {
            self.gap_us.fetch_max(gap_us, Relaxed);
        }
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn callback(&self, us: u64) {
        self.callback_us.fetch_max(us, Relaxed);
    }

    #[cfg(any(test, target_os = "macos"))]
    pub(crate) fn repark(&self, drift: bool, us: u64) {
        let counter = if drift { &self.drift } else { &self.other };
        counter.fetch_add(1, Relaxed);
        self.repark_us.fetch_max(us, Relaxed);
    }

    pub fn take(&self) -> [u64; 8] {
        [
            &self.reports, &self.drift, &self.other, &self.corrected, &self.dropped,
            &self.gap_us, &self.callback_us, &self.repark_us,
        ].map(|value| value.swap(0, Relaxed))
    }
}

pub fn take_tap_gauges() -> [u64; 8] {
    #[cfg(target_os = "macos")]
    { TAP.take() }
    #[cfg(not(target_os = "macos"))]
    { [0; 8] }
}

#[test]
fn input_gauges_take_once_and_ignore_long_pauses() {
    let tap = TapGauges::default();
    tap.report(GrabbedMove::Drop, 250_000);
    tap.report(GrabbedMove::Corrected { dx: 1.0, dy: 0.0 }, 250_001);
    tap.callback(17);
    tap.callback(9);
    tap.repark(true, 7);
    tap.repark(false, 10);
    assert_eq!(tap.take(), [2, 1, 1, 1, 1, 250_000, 17, 10]);
    assert_eq!(tap.take(), [0; 8]);
}

/// A warp shorter than this on both axes is not corrected (points).
pub const MIN_WARP_JUMP: f64 = 4.0;

/// An event counts as generated after the warp when its location is this close to the park
/// point on both axes (points). WindowServer may round or clamp the warp target slightly.
pub const PARK_LOCATION_TOLERANCE: f64 = 4.0;

/// How long (milliseconds) the last hand movement before the warp says anything about the next
/// one. A hand that paused for longer starts again from rest.
pub const HAND_HINT_MS: u64 = 40;

/// How long (milliseconds) after a park the focus trace lists every pointer event. Longer than
/// the 250 ms for which macOS can hold back local pointer events after a warp.
pub const WARP_SETTLE_MS: u64 = 400;

/// Decide whether the delta `(dx, dy)` carries the warp displacement `jump`, given the delta the
/// hand is expected to produce (`hint`: its previous delta, or zero from rest). Returns the
/// hand's part when it does.
///
/// The event is either `jump + hand` or `hand` alone. Whichever leaves the hand closer to `hint`
/// wins. With a park half a screen away this is only wrong when the hand's delta changes by more
/// than a quarter of a screen between two consecutive events.
pub fn split_warp_jump(dx: f64, dy: f64, jump: (f64, f64), hint: (f64, f64)) -> Option<(f64, f64)> {
    let (jx, jy) = jump;
    if ![dx, dy, jx, jy, hint.0, hint.1].iter().all(|v| v.is_finite()) {
        return None;
    }
    if jx.abs() <= MIN_WARP_JUMP && jy.abs() <= MIN_WARP_JUMP {
        return None;
    }
    // |e - J - v|^2 < |e - v|^2  <=>  (e - v) . J > |J|^2 / 2
    let along = (dx - hint.0) * jx + (dy - hint.1) * jy;
    (along > (jx * jx + jy * jy) / 2.0).then_some((dx - jx, dy - jy))
}

/// A sample this close (pixels) to where the cursor was before it was moved counts as measured
/// from there, whatever the hand did before. The rule of 0.8.0 to 0.8.6-beta.2, kept as it is.
pub const STALE_SAMPLE_NEAR: f64 = 128.0;

/// Windows: was the pointer sample at `at` measured from `old`, the place the cursor was moved
/// away from, and not from `new`, where it is now?
///
/// Windows computes the position of a hardware move before it calls the low-level hook and
/// applies it after the hook returns. A sample that was computed while the cursor was still at
/// `old` and reaches the hook after the cursor was put at `new` (a park, or the placement after
/// a release) is off by the whole distance between the two. Such a sample has to be recognised
/// at any speed: until 0.8.6-beta.2 only one within [`STALE_SAMPLE_NEAR`] of `old` was, so a
/// slow hand's sample was dropped and a fast hand's passed as motion of half a screen.
///
/// `hint` is the hand's previous delta (zero from rest) for the one sample that can be such a
/// leftover, the first after the cursor was moved; `None` for every later one, which is judged
/// by the old rule alone. With a hint the sample belongs to whichever origin leaves the hand
/// closer to what it was doing ([`split_warp_jump`]).
pub fn sample_from_before_move(
    at: (f64, f64),
    old: (f64, f64),
    new: (f64, f64),
    hint: Option<(f64, f64)>,
) -> bool {
    let from_old = (at.0 - old.0, at.1 - old.1);
    let from_new = (at.0 - new.0, at.1 - new.1);
    let dist_old = from_old.0.hypot(from_old.1);
    if dist_old < from_new.0.hypot(from_new.1) && dist_old <= STALE_SAMPLE_NEAR {
        return true;
    }
    hint.is_some_and(|hint| {
        split_warp_jump(from_new.0, from_new.1, (old.0 - new.0, old.1 - new.1), hint).is_some()
    })
}

/// What [`ParkWarpFilter::on_grabbed_move`] made of an event.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GrabbedMove {
    /// Nothing of the hand in it: a zero delta, or exactly the warp displacement.
    Drop,
    /// Real motion, unchanged.
    Hand { dx: f64, dy: f64 },
    /// The event carried the warp displacement; `(dx, dy)` is what the hand did.
    Corrected { dx: f64, dy: f64 },
}

impl GrabbedMove {
    /// The motion to forward, if any.
    pub fn delta(self) -> Option<(f64, f64)> {
        match self {
            Self::Drop => None,
            Self::Hand { dx, dy } | Self::Corrected { dx, dy } => Some((dx, dy)),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PendingWarp {
    /// Sum of the displacements of the warps no event has accounted for yet.
    jump: (f64, f64),
    park: (f64, f64),
}

pub mod crossing;
mod return_jump;
pub use return_jump::ReturnJump;
#[cfg(target_os = "macos")]
pub(crate) use return_jump::native;

/// Cancel any unresolved displacement when this Mac's input ownership changes.
pub fn cancel_return_jump() {
    #[cfg(target_os = "macos")]
    native::cancel();
}

/// Tracks park warps and takes their displacement out of the pointer event that carries it.
#[derive(Debug, Default)]
pub struct ParkWarpFilter {
    pending: Option<PendingWarp>,
    /// The hand's last delta and when it was seen.
    last_hand: Option<(f64, f64, u64)>,
}

impl ParkWarpFilter {
    pub const fn new() -> Self {
        Self { pending: None, last_hand: None }
    }

    /// A new grab begins: nothing from an earlier one is owed any more.
    pub fn begin_grab(&mut self) {
        self.pending = None;
    }

    /// The cursor is about to be warped from `from` to `to` (global points). With an unknown
    /// start nothing can be corrected.
    pub fn note_warp(&mut self, from: Option<(f64, f64)>, to: (f64, f64), _now_ms: u64) {
        let Some(from) = from.filter(|p| p.0.is_finite() && p.1.is_finite()) else {
            self.pending = None;
            return;
        };
        if !to.0.is_finite() || !to.1.is_finite() {
            self.pending = None;
            return;
        }
        let step = (to.0 - from.0, to.1 - from.1);
        // A second warp before any event: the next event carries both.
        let owed = self.pending.map_or((0.0, 0.0), |p| p.jump);
        self.pending = Some(PendingWarp {
            jump: (owed.0 + step.0, owed.1 + step.1),
            park: to,
        });
    }

    /// WindowServer put the cursor at `actual` instead of the requested park point.
    pub fn adopt_park(&mut self, actual: (f64, f64)) {
        if let Some(pending) = &mut self.pending {
            if actual.0.is_finite() && actual.1.is_finite() {
                pending.jump.0 += actual.0 - pending.park.0;
                pending.jump.1 += actual.1 - pending.park.1;
                pending.park = actual;
            }
        }
    }

    /// The hand moved by `(dx, dy)` while this computer held its own cursor.
    pub fn note_hand(&mut self, dx: f64, dy: f64, now_ms: u64) {
        if dx.is_finite() && dy.is_finite() {
            self.last_hand = Some((dx, dy, now_ms));
        }
    }

    /// The displacement still owed to an event, for traces and tests.
    pub fn pending_jump(&self) -> Option<(f64, f64)> {
        self.pending.map(|p| p.jump)
    }

    /// Where the cursor was parked by the warp that is still owed, for traces.
    pub fn pending_park(&self) -> Option<(f64, f64)> {
        self.pending.map(|p| p.park)
    }

    /// What the hand is expected to do in an event at `now_ms`: its last delta when that was a
    /// moment ago, zero from rest.
    pub fn hand_hint(&self, now_ms: u64) -> (f64, f64) {
        self.last_hand
            .filter(|(_, _, at)| now_ms.saturating_sub(*at) <= HAND_HINT_MS)
            .map_or((0.0, 0.0), |(hx, hy, _)| (hx, hy))
    }

    /// A pointer move seen while grabbed, located at `loc` (global points).
    pub fn on_grabbed_move(&mut self, loc: (f64, f64), dx: f64, dy: f64, now_ms: u64) -> GrabbedMove {
        if !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return GrabbedMove::Drop;
        }
        let Some(pending) = self.pending else {
            self.last_hand = Some((dx, dy, now_ms));
            return GrabbedMove::Hand { dx, dy };
        };
        let at_park = (loc.0 - pending.park.0).abs() <= PARK_LOCATION_TOLERANCE
            && (loc.1 - pending.park.1).abs() <= PARK_LOCATION_TOLERANCE;
        if !at_park {
            // Generated before the warp and delivered after it: real motion, nothing owed yet.
            self.last_hand = Some((dx, dy, now_ms));
            return GrabbedMove::Hand { dx, dy };
        }
        let hint = self.hand_hint(now_ms);
        match split_warp_jump(dx, dy, pending.jump, hint) {
            Some((hand_dx, hand_dy)) => {
                self.pending = None;
                if hand_dx.abs() < 1e-6 && hand_dy.abs() < 1e-6 {
                    return GrabbedMove::Drop;
                }
                self.last_hand = Some((hand_dx, hand_dy, now_ms));
                GrabbedMove::Corrected { dx: hand_dx, dy: hand_dy }
            }
            None => {
                // The displacement is in the first event made after the warp or in none. An
                // event located at the park point was made after it, so nothing is owed any
                // more. Left pending (until 0.8.6-beta.2, for 400 ms and longer), a later
                // report that turned round sharply was taken for "displacement plus hand" and
                // went out with the displacement taken off: the cursor leapt the other way.
                self.pending = None;
                self.last_hand = Some((dx, dy, now_ms));
                GrabbedMove::Hand { dx, dy }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1440 x 900 screen: crossing at the right edge, parked at the centre.
    const EDGE: (f64, f64) = (1439.0, 300.0);
    const PARK: (f64, f64) = (720.0, 450.0);
    const JUMP: (f64, f64) = (PARK.0 - EDGE.0, PARK.1 - EDGE.1);

    fn parked(hand: (f64, f64)) -> ParkWarpFilter {
        let mut filter = ParkWarpFilter::new();
        filter.note_hand(hand.0, hand.1, 1_000);
        filter.begin_grab();
        filter.note_warp(Some(EDGE), PARK, 1_000);
        filter
    }

    #[test]
    fn the_hands_part_of_the_event_after_a_park_warp_survives_at_any_speed() {
        // What 0.8.3 did with these events: it dropped the first (hand within 4 points of
        // still) and forwarded every other one whole, displacement included.
        for hand in [(0.0, 0.0), (2.0, -1.0), (5.0, 0.0), (30.0, 4.0), (120.0, -15.0), (400.0, 60.0), (650.0, 0.0)] {
            let mut filter = parked(hand);
            let got = filter.on_grabbed_move(PARK, JUMP.0 + hand.0, JUMP.1 + hand.1, 1_008);
            if hand == (0.0, 0.0) {
                assert_eq!(got, GrabbedMove::Drop);
            } else {
                assert_eq!(got, GrabbedMove::Corrected { dx: hand.0, dy: hand.1 }, "hand {hand:?}");
            }
            // Only one event carries the displacement.
            assert_eq!(filter.pending_jump(), None);
            assert_eq!(
                filter.on_grabbed_move(PARK, hand.0 + 1.0, hand.1, 1_016),
                GrabbedMove::Hand { dx: hand.0 + 1.0, dy: hand.1 }
            );
        }
    }

    #[test]
    fn an_acceleration_burst_right_at_the_crossing_is_still_told_apart() {
        // 100 points in the crossing event, 400 in the next: the delta changed by 300.
        let mut filter = parked((100.0, 0.0));
        assert_eq!(
            filter.on_grabbed_move(PARK, JUMP.0 + 400.0, JUMP.1, 1_008),
            GrabbedMove::Corrected { dx: 400.0, dy: 0.0 }
        );
        // The limit: a change of more than half the park distance in one event is ambiguous
        // and is taken as real motion. The cursor then loses the displacement once, as before.
        let mut filter = parked((10.0, 0.0));
        let far = 10.0 + JUMP.0.hypot(JUMP.1);
        assert!(matches!(
            filter.on_grabbed_move(PARK, JUMP.0 + far, JUMP.1, 1_008),
            GrabbedMove::Hand { .. }
        ));
    }

    #[test]
    fn events_from_before_the_warp_and_a_system_that_adds_no_displacement_pass_unchanged() {
        // Still located at the edge: generated before the warp. The displacement stays owed.
        let mut filter = parked((40.0, 0.0));
        assert_eq!(
            filter.on_grabbed_move(EDGE, 40.0, 1.0, 1_002),
            GrabbedMove::Hand { dx: 40.0, dy: 1.0 }
        );
        assert_eq!(filter.pending_jump(), Some(JUMP));
        assert_eq!(
            filter.on_grabbed_move(PARK, JUMP.0 + 38.0, JUMP.1, 1_010),
            GrabbedMove::Corrected { dx: 38.0, dy: 0.0 }
        );

        // A system that never adds the displacement: every event is the hand's own, also a
        // sharp reversal, and nothing is owed after the first event at the park point.
        let mut filter = parked((40.0, 0.0));
        for (i, hand) in [(40.0, 0.0), (35.0, 2.0), (-60.0, 0.0), (-480.0, 5.0)].into_iter().enumerate() {
            assert_eq!(
                filter.on_grabbed_move(PARK, hand.0, hand.1, 1_008 + 8 * i as u64),
                GrabbedMove::Hand { dx: hand.0, dy: hand.1 }
            );
            assert_eq!(filter.pending_jump(), None);
        }
    }

    #[test]
    fn the_displacement_is_also_removed_when_the_hand_rests_first_or_events_were_held_back() {
        // The flick ended with the crossing. The hand moves again two seconds later, from rest:
        // the old 60 ms window had long closed and the event passed whole.
        let mut filter = parked((300.0, 0.0));
        assert_eq!(
            filter.on_grabbed_move(PARK, JUMP.0 - 6.0, JUMP.1 + 2.0, 3_000),
            GrabbedMove::Corrected { dx: -6.0, dy: 2.0 }
        );
        // macOS held local events back for 250 ms after the warp.
        let mut filter = parked((80.0, 0.0));
        assert_eq!(
            filter.on_grabbed_move(PARK, JUMP.0 + 70.0, JUMP.1, 1_251),
            GrabbedMove::Corrected { dx: 70.0, dy: 0.0 }
        );
    }

    #[test]
    fn two_warps_before_an_event_add_up_and_a_new_grab_owes_nothing() {
        let mut filter = parked((20.0, 0.0));
        // The watchdog parks again from a drifted position, and WindowServer rounds the target.
        filter.note_warp(Some((700.0, 430.0)), PARK, 1_100);
        filter.adopt_park((720.5, 450.0));
        let jump = (JUMP.0 + 20.5, JUMP.1 + 20.0);
        assert_eq!(filter.pending_jump(), Some(jump));
        assert_eq!(
            filter.on_grabbed_move((720.5, 450.0), jump.0 + 9.0, jump.1, 1_108),
            GrabbedMove::Corrected { dx: 9.0, dy: 0.0 }
        );

        let mut filter = parked((20.0, 0.0));
        filter.begin_grab();
        assert_eq!(filter.pending_jump(), None);
        filter.note_warp(None, PARK, 1_200);
        assert_eq!(filter.pending_jump(), None);
        assert_eq!(filter.on_grabbed_move(PARK, 0.0, 0.0, 1_208), GrabbedMove::Drop);
        assert_eq!(filter.on_grabbed_move(PARK, f64::NAN, 1.0, 1_208), GrabbedMove::Drop);
    }

    #[test]
    fn a_short_re_park_is_corrected_too_and_never_by_more_than_its_own_length() {
        let mut filter = ParkWarpFilter::new();
        filter.begin_grab();
        filter.note_warp(Some((700.0, 450.0)), PARK, 5_000);
        assert_eq!(
            filter.on_grabbed_move(PARK, 20.0 + 3.0, 0.0, 5_008),
            GrabbedMove::Corrected { dx: 3.0, dy: 0.0 }
        );
        // A warp of a few points is left alone.
        filter.note_warp(Some((718.0, 450.0)), PARK, 6_000);
        assert_eq!(
            filter.on_grabbed_move(PARK, 2.0, 0.0, 6_008),
            GrabbedMove::Hand { dx: 2.0, dy: 0.0 }
        );
        assert_eq!(filter.pending_jump(), None);
    }

    #[test]
    fn a_sample_measured_from_before_the_cursor_was_moved_is_recognised_at_any_speed() {
        // Windows, 1920 x 1080: crossing at the right edge, parked at the centre.
        let (old, new) = ((1919.0, 500.0), (960.0, 540.0));
        for hand in [(1.0, 0.0), (30.0, 4.0), (120.0, -15.0), (129.0, 0.0), (300.0, 20.0), (430.0, 0.0)] {
            let stale = (old.0 + hand.0, old.1 + hand.1);
            let fresh = (new.0 + hand.0, new.1 + hand.1);
            // The hand keeps doing what it did in the report before.
            assert!(sample_from_before_move(stale, old, new, Some(hand)), "stale {hand:?}");
            assert!(!sample_from_before_move(fresh, old, new, Some(hand)), "fresh {hand:?}");
            // From rest, or with nothing known about the hand.
            assert!(sample_from_before_move(stale, old, new, Some((0.0, 0.0))), "stale from rest {hand:?}");
            assert!(!sample_from_before_move(fresh, old, new, Some((0.0, 0.0))), "fresh from rest {hand:?}");
            // The rule until 0.8.6-beta.2: only a slow hand's leftover was recognised.
            let slow = hand.0.hypot(hand.1) <= STALE_SAMPLE_NEAR;
            assert_eq!(sample_from_before_move(stale, old, new, None), slow, "old rule {hand:?}");
            assert!(!sample_from_before_move(fresh, old, new, None));
        }
        // A fast hand that stops with the crossing: the old rule still holds next to the hint.
        assert!(sample_from_before_move((old.0 + 5.0, old.1), old, new, Some((640.0, 0.0))));
        // The limit: a hand that slows by more than half the distance in one report, and by
        // too little for the old rule. Taken for fresh motion, as every such sample was before.
        assert!(!sample_from_before_move((old.0 + 140.0, old.1), old, new, Some((640.0, 0.0))));
        // The other limit: a fresh report that grows by more than half the distance.
        assert!(sample_from_before_move((new.0 + 520.0, new.1), old, new, Some((30.0, 0.0))));
    }

    #[test]
    fn review_mac_no_jump_sharp_reversal_within_settle_must_not_be_inverted() {
        // Mac 1440x900 crosses right edge (1439, 300) -> parked at (720, 450), jump = (-719, 150).
        // System does NOT add the warp displacement (e.g. trackpad / MacWarp::NoJump),
        // or the first post-warp event was uncorrected so `pending` stays armed for 400 ms.
        let mut filter = parked((50.0, 0.0));
        // Normal motion on Windows right after crossing (no warp jump added):
        assert_eq!(
            filter.on_grabbed_move(PARK, 50.0, 0.0, 1_008),
            GrabbedMove::Hand { dx: 50.0, dy: 0.0 }
        );
        // 8 ms later (within WARP_SETTLE_MS = 400 ms), user flicks sharply back left (-340 pt):
        let got = filter.on_grabbed_move(PARK, -340.0, 0.0, 1_016);
        assert_eq!(
            got,
            GrabbedMove::Hand { dx: -340.0, dy: 0.0 },
            "genuine sharp reverse flick was inverted into opposite-direction jump: {got:?}"
        );
    }

    /// Known limit, kept as a record (review of 2026-12-21). A displacement that came in two
    /// halves, both in events located at the park point, is not recognised: each half passes
    /// as the hand's. No measurement shows macOS doing this (the displacement is the
    /// difference between two cursor positions, so one event holds all of it), and telling a
    /// half from a sharp turn of the hand would cost real motion. The focus trace lists every
    /// move of the 400 ms after a park, so one session on hardware settles it.
    #[test]
    fn a_displacement_split_over_two_reports_is_not_recognised() {
        let mut filter = parked((100.0, 0.0));
        let half = (JUMP.0 / 2.0 + 100.0, JUMP.1 / 2.0);
        for at in [1_008, 1_016] {
            assert_eq!(
                filter.on_grabbed_move(PARK, half.0, half.1, at),
                GrabbedMove::Hand { dx: half.0, dy: half.1 }
            );
        }
    }
}

#[test]
fn gauge_released_generation_cannot_reopen_or_extend_a_capture_gap() {
    let gaps = CaptureGaps::default();
    gaps.begin(1);
    gaps.observe_for(1, 100);
    assert_eq!(gaps.take(150), [-1, 0, 50, 1]);
    gaps.reset();
    gaps.observe_for(1, 200);
    assert_eq!(gaps.take(3_000_000), [-1, 0, -1, 0]);
    gaps.begin(3);
    gaps.observe_for(1, 3_000_001);
    gaps.observe_for(3, 3_100_000);
    gaps.observe_for(1, 3_500_000);
    assert_eq!(gaps.take(4_000_000), [-1, 0, 900_000, 1]);
}

#[test]
fn gauge_open_and_completed_gaps_preserve_rest_and_reset_on_release() {
    let gaps = CaptureGaps::default();
    assert_eq!(gaps.take(1), [-1, 0, -1, 0]);
    gaps.begin(1);
    gaps.observe_for(1, 1);
    for (ms, count) in [(249, 0), (250, 0), (251, 1)] {
        let t = gaps.last.load(Relaxed) + ms * 1000;
        gaps.observe_for(1, t);
        assert_eq!(gaps.take(t + 2_000_000), [(ms * 1000) as i64, count, 2_000_000, if ms == 249 {2} else {1}]);
    }
    gaps.reset();
    assert_eq!(gaps.take(9_000_000), [-1, 0, -1, 0]);
}

#[test]
#[ignore = "manual observer cost, no capture hooks"]
fn cost_of_motion_gauges() {
    use std::hint::black_box;
    use std::time::Instant;
    let gaps = CaptureGaps::default();
    gaps.begin(1);
    let base = Instant::now();
    let run = |on: bool| {
        let begin = Instant::now();
        for _ in 0..100_000 {
            let now = black_box(Instant::now());
            if on {
                gaps.observe_for(1, now.saturating_duration_since(base).as_micros() as u64 + 1);
            }
        }
        begin.elapsed().as_nanos() as i64 / 100_000
    };
    let _ = run(true);
    let pairs: Vec<_> = (0..9).map(|i| {
        if i % 2 == 0 { let off = run(false); run(true) - off }
        else { let on = run(true); on - run(false) }
    }).collect();
    println!("capture extra ns/report {pairs:?}, bytes {}", size_of::<CaptureGaps>());
}
