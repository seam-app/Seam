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

/// A warp shorter than this on both axes is not corrected (points).
pub const MIN_WARP_JUMP: f64 = 4.0;

/// An event counts as generated after the warp when its location is this close to the park
/// point on both axes (points). WindowServer may round or clamp the warp target slightly.
pub const PARK_LOCATION_TOLERANCE: f64 = 4.0;

/// How long (milliseconds) the last hand movement before the warp says anything about the next
/// one. A hand that paused for longer starts again from rest.
pub const HAND_HINT_MS: u64 = 40;

/// How long (milliseconds) after a warp an event that does not look like it carries the warp
/// displacement still leaves the correction pending. Longer than the 250 ms for which macOS can
/// hold back local pointer events after a warp.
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
    warped_ms: u64,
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
    pub fn note_warp(&mut self, from: Option<(f64, f64)>, to: (f64, f64), now_ms: u64) {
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
            warped_ms: now_ms,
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
        let hint = self
            .last_hand
            .filter(|(_, _, at)| now_ms.saturating_sub(*at) <= HAND_HINT_MS)
            .map_or((0.0, 0.0), |(hx, hy, _)| (hx, hy));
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
                let small = pending.jump.0.abs() <= MIN_WARP_JUMP && pending.jump.1.abs() <= MIN_WARP_JUMP;
                if small || now_ms.saturating_sub(pending.warped_ms) > WARP_SETTLE_MS {
                    self.pending = None;
                }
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
        // fast reversal, and the correction lapses after the settle time.
        let mut filter = parked((40.0, 0.0));
        for (i, hand) in [(40.0, 0.0), (35.0, 2.0), (-60.0, 0.0), (-200.0, 5.0)].into_iter().enumerate() {
            assert_eq!(
                filter.on_grabbed_move(PARK, hand.0, hand.1, 1_008 + 8 * i as u64),
                GrabbedMove::Hand { dx: hand.0, dy: hand.1 }
            );
        }
        assert_eq!(filter.pending_jump(), Some(JUMP));
        assert!(matches!(
            filter.on_grabbed_move(PARK, 3.0, 0.0, 1_001 + WARP_SETTLE_MS),
            GrabbedMove::Hand { .. }
        ));
        assert_eq!(filter.pending_jump(), None);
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
}
