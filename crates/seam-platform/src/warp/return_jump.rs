//! What the Mac tap can infer about a displacement in a hand report after entry.
use super::split_warp_jump;

type Point = (f64, f64);

/// One placement, including an outstanding warp from the preceding grab, if known.
/// The tap never waits for a report. The deadline only bounds how long a match is possible.
#[derive(Debug, Default)]
pub struct ReturnJump {
    released: Option<Point>,
    posted: Option<Post>,
}

#[derive(Debug)]
struct Post {
    before: Point,
    entry: Point,
    at_ms: u64,
    last: Option<Point>,
    latest: Option<Point>,
    earlier: [Option<Earlier>; 3],
    largest_step: f64,
    first: bool,
    candidates: [Option<Point>; 3],
}

#[derive(Debug, Clone, Copy)]
struct Earlier {
    point: Point,
    superseded_ms: u64,
    // Event timestamps have their own clock. Compare only with other events.
    superseded_stamp: u64,
}

fn finite((x, y): Point) -> bool {
    x.is_finite() && y.is_finite()
}

fn near(a: Point, b: Point) -> bool {
    (a.0 - b.0).abs() <= 1. && (a.1 - b.1).abs() <= 1.
}

impl ReturnJump {
    pub fn cancel(&mut self) {
        *self = Self::default();
    }

    pub fn release(&mut self, pending: Option<Point>) {
        self.cancel();
        self.released = pending.filter(|&p| finite(p));
    }

    /// The caller supplies the actual OS reading and final clamped global point.
    pub fn post(&mut self, before: Option<Point>, entry: Point, at_ms: u64) {
        let park = self.released.take();
        self.posted = None;
        let Some(before) = before.filter(|&p| finite(p) && finite(entry)) else {
            return;
        };
        let step = (entry.0 - before.0, entry.1 - before.1);
        if !finite(step) || step == (0., 0.) {
            return;
        }
        let both = park.map(|p| (p.0 + step.0, p.1 + step.1));
        self.posted = Some(Post {
            before,
            entry,
            at_ms,
            last: None,
            latest: None,
            earlier: [None; 3],
            largest_step: 0.,
            first: true,
            candidates: [Some(step), park, both],
        });
    }

    /// Called only for our tagged moves. A hand report is never placement evidence.
    pub fn own(&mut self, at: Point) {
        if let Some(post) = &self.posted {
            self.own_at(at, post.at_ms);
        }
    }

    pub fn own_at(&mut self, at: Point, now_ms: u64) {
        self.own_stamped(at, now_ms, 0);
    }

    pub fn own_stamped(&mut self, at: Point, now_ms: u64, stamp: u64) {
        if let Some(post) = &mut self.posted {
            if finite(at) && (post.last.is_some() || near(at, post.entry)) {
                if let Some(previous) = post.last {
                    let size = (at.0 - previous.0).hypot(at.1 - previous.1);
                    post.largest_step = post.largest_step.max(size);
                }
                post.last = Some(at);
                if let Some(previous) = post.latest.replace(at) {
                    post.earlier.rotate_right(1);
                    post.earlier[0] = Some(Earlier {
                        point: previous,
                        superseded_ms: now_ms,
                        superseded_stamp: stamp,
                    });
                }
            }
        }
    }

    pub fn hand(&mut self, at: Point, raw: Point, now_ms: u64) -> Point {
        self.hand_stamped(at, raw, now_ms, 0)
    }

    pub fn hand_stamped(&mut self, at: Point, raw: Point, now_ms: u64, stamp: u64) -> Point {
        let Some(post) = &mut self.posted else { return raw };
        if now_ms < post.at_ms || now_ms - post.at_ms >= 150 {
            self.cancel();
            return raw;
        }
        if !finite(at) || near(at, post.before) || !finite(raw) || raw == (0., 0.) {
            return raw;
        }
        let Some(previous) = post.last else { return raw };
        let moved = (at.0 - previous.0, at.1 - previous.1);
        let first = std::mem::take(&mut post.first);
        if let Some(latest) = post.latest {
            let inward = (latest.0 - post.entry.0, latest.1 - post.entry.1);
            let past = (at.0 - latest.0) * inward.0 + (at.1 - latest.1) * inward.1;
            // A sideways step or the start of a reversal can prove the
            // latest post landed just as well as further inward progress.
            let follows = crate::standstill::same_place((at.0 - latest.0, at.1 - latest.1), raw);
            let here = crate::standstill::same_place(latest, at);
            if here || past > 0. || follows {
                post.earlier.fill(None);
                if !here {
                    post.latest = None;
                }
            }
        }
        // The tap sees our own move before the system applies it. A hand
        // report already on its way can still show an earlier own place.
        // A real turn can land exactly there too. Delivery time and speed
        // alone are insufficient. Require strict creation order as well.
        let earlier = post.earlier.iter().flatten().find(|old| crate::standstill::same_place(old.point, at));
        let old_stamp = earlier.is_some_and(|old| {
            stamp != 0 && stamp < old.superseded_stamp
                && now_ms.checked_sub(old.superseded_ms).is_some_and(|age| age < 10)
        });
        let along = |p: Point| moved.0 * p.0 + moved.1 * p.1;
        // A queued report at the old point cannot establish that the cursor
        // went back there. Otherwise the next, genuine turn looks stationary.
        // Even without timestamps a delta pointing away cannot prove arrival.
        let at_entry = crate::standstill::same_place(at, post.entry);
        let contradicted = (at_entry || earlier.is_some()) && along(raw) <= 0.;
        if !old_stamp && !contradicted {
            post.last = Some(at);
        }
        let standing = crate::standstill::same_place(previous, at) || old_stamp;
        let plausible = |hand: Point| {
            // A real fast stroke may stop at a border after just a fraction
            // of its travel. Any progress along raw is enough to protect it.
            standing
                || (along(raw) <= 0.
                    && along(hand) > 0.
                    && along(hand) >= (hand.0 * hand.0 + hand.1 * hand.1) / 4.
                    && moved.0.abs() <= 3. * hand.0.abs() + 2.
                    && moved.1.abs() <= 3. * hand.1.abs() + 2.)
        };
        // Compare all plausible displacements to the SAME raw report. Never
        // subtract twice or let a contaminated hand hint justify a correction.
        let mut best = None;
        let mut distance = f64::INFINITY;
        for candidate in &mut post.candidates {
            let Some(jump) = *candidate else { continue };
            let length = jump.0.hypot(jump.1);
            // After the first chance a real 430-unit mouse report must
            // never match, even on a portrait display with a 540-unit jump.
            if length <= 430. {
                *candidate = None;
            }
            if length < 240. {
                continue;
            }
            let Some(hand) = split_warp_jump(raw.0, raw.1, jump, (0., 0.)) else {
                continue;
            };
            let residual = hand.0.hypot(hand.1);
            if (!first && residual >= length - 430.) || (old_stamp && residual > (2. * post.largest_step).max(30.)) {
                continue;
            }
            if residual < distance && residual <= 400. && residual < length / 3. && plausible(hand) {
                // A clamped flick can be just as large as the displacement.
                // Without position evidence never manufacture a turn back.
                best = Some(if standing && raw.0 * hand.0 + raw.1 * hand.1 < 0. {
                    (0., 0.)
                } else {
                    hand
                });
                distance = residual;
            }
        }
        post.largest_step = post.largest_step.max(raw.0.hypot(raw.1));
        if best.is_some() || post.candidates.iter().all(Option::is_none) {
            self.cancel();
        }
        best.unwrap_or(raw)
    }
}

// The injector posts, the tap sees the post and subsequent physical reports.
// Never wait for another thread. A collision loses the inference, not a report.
#[cfg(any(target_os = "macos", test))]
pub(crate) mod native {
    use super::{Point, ReturnJump};
    use std::sync::{
        atomic::{AtomicU64, AtomicU8, Ordering::Relaxed},
        Mutex,
    };

    // Read once before the tap starts. Only an explicit opt-in can arm the
    // filter. Without it the tap stays idle, including before initialization.
    #[cfg(target_os = "macos")]
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();

    #[derive(Clone, Copy, Default)]
    pub struct Mode {
        enabled: bool,
    }

    #[cfg(target_os = "macos")]
    pub fn prepare() {
        MODE.get_or_init(|| Mode::parse(std::env::var("SEAM_MAC_RETURN_JUMP").ok().as_deref()));
    }

    #[cfg(target_os = "macos")]
    pub fn mode() -> Mode {
        MODE.get().copied().unwrap_or_default()
    }

    static GENERATION: AtomicU64 = AtomicU64::new(1);
    static LIVE: AtomicU64 = AtomicU64::new(0);
    // 0 idle, 1 posted, 2 seen. A fresh post never inherits confirmation.
    static STAGE: AtomicU8 = AtomicU8::new(0);
    static STATE: Mutex<Option<ReturnJump>> = Mutex::new(None);

    pub fn cancel() {
        GENERATION.fetch_add(1, Relaxed);
        STAGE.store(0, Relaxed);
    }

    pub fn active() -> bool {
        STAGE.load(Relaxed) != 0
    }

    fn visit<T>(start: bool, f: impl FnOnce(&mut ReturnJump) -> T) -> Option<T> {
        let generation = GENERATION.load(Relaxed);
        if !start && LIVE.load(Relaxed) != generation {
            return None;
        }
        let Ok(mut slot) = STATE.try_lock() else {
            cancel();
            return None;
        };
        if LIVE.load(Relaxed) != generation {
            if !start {
                return None;
            }
            *slot = None;
        }
        let jump = slot.get_or_insert_with(ReturnJump::default);
        let result = f(jump);
        let live = jump.posted.is_some() || jump.released.is_some();
        let stage = jump.posted.as_ref().map_or(0, |post| 1 + u8::from(post.last.is_some()));
        LIVE.store(if live { generation } else { 0 }, Relaxed);
        drop(slot);
        if GENERATION.load(Relaxed) != generation {
            return None;
        }
        STAGE.store(stage, Relaxed);
        Some(result)
    }

    impl Mode {
        fn parse(value: Option<&str>) -> Self {
            Self { enabled: value == Some("1") }
        }

        pub fn release(self, pending: impl FnOnce() -> Option<Point>) {
            if self.enabled {
                let pending = pending();
                visit(true, |jump| jump.release(pending));
            }
        }

        pub fn post(self, entry: Point, measure: impl FnOnce() -> (Option<Point>, u64)) {
            if self.enabled {
                let (before, now_ms) = measure();
                STAGE.store(0, Relaxed);
                visit(true, |jump| jump.post(before, entry, now_ms));
            }
        }
    }

    pub fn own(at: Point, now_ms: u64, stamp: u64) -> bool {
        visit(false, |jump| {
            let unseen = jump.posted.as_ref().is_some_and(|post| post.last.is_none());
            jump.own_stamped(at, now_ms, stamp);
            unseen && jump.posted.as_ref().is_some_and(|post| post.last.is_some())
        })
        .unwrap_or(false)
    }
    pub fn hand(at: Point, raw: Point, now_ms: u64, stamp: impl FnOnce() -> u64) -> Point {
        if STAGE.load(Relaxed) != 2 {
            return raw;
        }
        let stamp = stamp();
        visit(false, |jump| jump.hand_stamped(at, raw, now_ms, stamp)).unwrap_or(raw)
    }

    #[test]
    fn return_jump_beta6_default_then_opt_in_contention_and_cancellation() {
        use super::tests::{EDGE, OLD};
        let raw = (-1280., 0.);
        let hand = |at, raw, ms| self::hand(at, raw, ms, || ms);
        let own = |at, ms| self::own(at, ms, ms);
        let pinned = |mode: Mode| {
            let top = (1280., 0.);
            let inside = (1280., 50.);
            mode.release(|| None);
            mode.post(top, || (Some(OLD), 1));
            if active() {
                own(top, 2);
                own(inside, 3);
            }
            hand(inside, (0., -717.), 4)
        };
        let settings = [None, Some(""), Some("0"), Some("true"), Some("7"), Some(" 1")];
        for off in std::iter::once(Mode::default()).chain(settings.map(Mode::parse)) {
            assert_eq!(pinned(off), (0., -717.));
            off.release(|| panic!("unexpected park lock"));
            off.post(EDGE, || panic!("unexpected measurement"));
            assert!(!active());
            assert!(!own(EDGE, 2));
            for input in [raw, (0., -717.), (-1199.75, 0.), (3., 0.), (0., 0.)] {
                assert_eq!(self::hand(EDGE, input, 3, || panic!("unexpected timestamp")), input);
            }
        }
        let on = Mode::parse(Some("1"));
        assert_eq!(pinned(on), (0., 0.));
        let start = || {
            on.release(|| None);
            on.post(EDGE, || (Some(OLD), 1));
            assert!(active());
        };

        start();
        {
            // No try_lock before confirmation, even during an injection.
            let _held = STATE.lock().unwrap();
            assert_eq!(hand(EDGE, raw, 2), raw);
        }
        assert!(active());
        assert!(own(EDGE, 3));
        {
            let _held = STATE.lock().unwrap();
            assert_eq!(hand(EDGE, raw, 4), raw);
        }
        assert!(!active());
        assert_eq!(hand(EDGE, raw, 5), raw);

        // Missing or invalid measurement affects this post alone.
        on.post(EDGE, || (None, 6));
        assert!(!own(EDGE, 7));
        assert_eq!(hand(EDGE, raw, 8), raw);
        start();
        assert_eq!(hand(EDGE, raw, 2), raw);
        start();
        assert!(own(EDGE, 2));
        cancel();
        assert!(!active());
        assert_eq!(hand(EDGE, raw, 3), raw);
        start();
        assert_eq!(hand(EDGE, raw, 2), raw);
        assert!(own(EDGE, 3));
        assert_eq!(hand(EDGE, raw, 4), (0., 0.));
        assert!(!active());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) const OLD: Point = (1280., 720.);
    pub(super) const EDGE: Point = (0., 720.);

    fn armed(old: Point, edge: Point) -> ReturnJump {
        let mut jump = ReturnJump::default();
        jump.post(Some(old), edge, 50);
        jump.own(edge);
        jump
    }

    #[test]
    fn return_jump_both_sides_and_an_oblique_placement_after_reassociation() {
        for edge in [EDGE, (2559., 720.), (0., 0.), (2559., 1439.)] {
            for dx in [-400., -30., -1., 0., 1., 30., 400.] {
                let mut jump = armed(OLD, edge);
                for ms in 51..58 {
                    assert_eq!(jump.hand(edge, (dx, 0.), ms), (dx, 0.));
                }
                let raw = (edge.0 - OLD.0 + dx, edge.1 - OLD.1);
                let keep = if raw.0 * dx < 0. { 0. } else { dx };
                assert_eq!(jump.hand(edge, raw, 58), (keep, 0.));
                assert_eq!(jump.hand(edge, raw, 59), raw);
            }
        }
    }

    #[test]
    fn return_jump_no_inference_from_an_unseen_post_or_invalid_geometry() {
        let raw = (-1275., 0.);
        for point in [None, Some((f64::NAN, 2.)), Some((f64::INFINITY, 2.)), Some(EDGE)] {
            let mut jump = armed(OLD, EDGE);
            jump.post(point, EDGE, 51);
            jump.own(EDGE);
            assert_eq!(jump.hand(EDGE, raw, 52), raw);
        }
        let mut jump = ReturnJump::default();
        jump.post(Some(OLD), EDGE, 50);
        jump.own((32., 720.));
        assert_eq!(jump.hand(EDGE, raw, 51), raw);
        jump.own(EDGE);
        assert_eq!(jump.hand(OLD, raw, 52), raw);
        // The cost of not inventing a reversal at a pinned border: the
        // genuine five units in this one stationary report are lost too.
        assert_eq!(jump.hand(EDGE, raw, 53), (0., 0.));
    }

    #[test]
    fn return_jump_limit_cancellation_and_quick_successive_placements() {
        let raw = (-1275., 0.);
        let mut jump = armed(OLD, EDGE);
        assert_eq!(jump.hand(EDGE, raw, 200), raw);
        for at in 201..250 {
            jump.post(Some(OLD), EDGE, at);
            jump.own(EDGE);
            assert_eq!(jump.hand(EDGE, raw, at), (0., 0.));
            assert_eq!(jump.hand(EDGE, raw, at), raw);
        }
        let mut jump = armed(OLD, EDGE);
        jump.cancel();
        assert_eq!(jump.hand(EDGE, raw, 51), raw);
        let mut jump = armed(OLD, EDGE);
        jump.post(Some(EDGE), OLD, 51);
        jump.own(OLD);
        assert_eq!(jump.hand(OLD, raw, 52), raw);
        assert_eq!(jump.hand(OLD, (1280., 0.), 53), (0., 0.));
    }

    #[test]
    fn return_jump_small_vector_is_one_chance_and_a_split_is_not_guessed() {
        let mut jump = armed((239., 720.), EDGE);
        assert_eq!(jump.hand(EDGE, (-239., 0.), 51), (-239., 0.));
        for n in [240., 400., 430.] {
            let mut jump = armed((n, 720.), EDGE);
            assert_eq!(jump.hand(EDGE, (0., 0.), 51), (0., 0.));
            assert_eq!(jump.hand(EDGE, (-n, 0.), 52), (0., 0.));
            let mut jump = armed((n, 720.), EDGE);
            assert_eq!(jump.hand(EDGE, (-1., 0.), 51), (-1., 0.));
            assert_eq!(jump.hand(EDGE, (-n, 0.), 52), (-n, 0.));
        }
        let mut jump = armed(OLD, EDGE);
        for dx in [-640., -640., -450., -75., 1280., -879.] {
            assert_eq!(jump.hand(EDGE, (dx, 0.), 51), (dx, 0.));
        }
        assert_eq!(jump.hand(EDGE, (-880., 0.), 199), (0., 0.));
    }

    #[test]
    fn return_jump_standing_series_keeps_normal_carries_and_catch_up() {
        use crate::standstill::{Rect, StandstillRepair, Step};
        let displays = [Rect {
            x: 0.,
            y: 0.,
            w: 2560.,
            h: 1440.,
        }];
        let at = (40., 720.);
        let run = |bad: usize, fix: bool, follow: bool| {
            let mut jump = armed(OLD, EDGE);
            jump.own(at);
            let mut repair = StandstillRepair::new();
            repair.arm(50);
            repair.on_own_move(EDGE);
            repair.on_own_move(at);
            let mut steps = Vec::new();
            for i in 1..=8 {
                let point = if follow && i == 5 { (42., 720.) } else { at };
                let raw = if i == bad { (-1278., 0.) } else { (2., 0.) };
                let now = 50 + i as u64;
                let hand = if fix { jump.hand(point, raw, now) } else { raw };
                if hand != (0., 0.) {
                    steps.push(repair.on_hand_report(point, hand.0, hand.1, &displays, now));
                }
            }
            steps
        };
        let clean = run(0, false, false);
        assert_eq!(clean[4], Step::Carry { dx: 10., dy: 0. });
        assert_eq!(run(4, false, false)[4], Step::Carry { dx: -1270., dy: 0. });
        assert_eq!(run(0, true, false), clean);
        for i in 1..=8 {
            assert_eq!(run(i, true, false), clean[..7]);
        }
        let followed = run(0, false, true);
        assert_eq!(followed[4], Step::CatchUp { dx: 8., dy: 0. });
        assert_eq!(run(4, true, true)[3], Step::CatchUp { dx: 6., dy: 0. });
    }

    #[test]
    fn return_jump_a_hand_confirming_or_passing_the_latest_place_makes_the_entry_real() {
        for x in [9., 12.] {
            for raw in [-967., -1200., -1277.] {
                let mut jump = armed(OLD, EDGE);
                jump.own_stamped((9., 720.), 51, 100);
                assert_eq!(jump.hand((x, 720.), (3., 0.), 52), (3., 0.));
                assert_eq!(jump.hand_stamped(EDGE, (raw, 0.), 54, 99), (raw, 0.));
            }
        }
        // Even before confirmation a 9-unit step cannot explain a
        // residual of 80 or 313 at a stamp from the previous move.
        for raw in [-967., -1200.] {
            let mut jump = armed(OLD, EDGE);
            jump.own_stamped((9., 720.), 51, 100);
            assert_eq!(jump.hand_stamped(EDGE, (raw, 0.), 54, 99), (raw, 0.));
        }
    }

    #[test]
    fn return_jump_an_entry_report_cannot_pin_the_next_turn() {
        for confirmed in [false, true] {
            for stamp in [0, 9, 10, 11] {
                let mut jump = armed(OLD, EDGE);
                let inside = (50., 720.);
                jump.own_stamped(inside, 51, 10);
                if confirmed {
                    assert_eq!(jump.hand_stamped(inside, (3., 0.), 51, 11), (3., 0.));
                }
                for ms in [52, 53] {
                    assert_eq!(jump.hand_stamped(EDGE, (3., 0.), ms, stamp), (3., 0.));
                }
                let turn = (-1200., 0.);
                assert_eq!(jump.hand_stamped(EDGE, turn, 55, 12), turn);
            }
        }
    }

    #[test]
    fn return_jump_never_infers_opposite_travel_while_standing() {
        for (at, hand) in [
            (EDGE, (3., 0.)),
            ((0.25, 720.), (3., 0.)),
            ((3., 720.), (3., 0.)),
            ((50., 720.), (4., 0.)),
            ((50., 720.), (4.01, 0.)),
            ((50., 720.), (3., 1.)),
            ((50., 720.), (80., 0.)),
            ((1300., 720.), (3., 0.)),
        ] {
            let mut jump = armed(OLD, EDGE);
            jump.own_stamped(at, 51, 10);
            let raw = (-1280. + hand.0, hand.1);
            assert_eq!(jump.hand_stamped(at, raw, 52, 11), (0., 0.));
            assert_eq!(jump.hand_stamped(at, raw, 53, 12), raw);
        }
        let mut jump = armed(OLD, EDGE);
        jump.own_stamped((50., 720.), 51, 10);
        jump.own_stamped((60., 720.), 52, 20);
        assert_eq!(jump.hand_stamped((50., 720.), (-1277., 0.), 53, 15), (0., 0.));
    }

    #[test]
    fn return_jump_deliberate_reversal_five_ms_after_entry() {
        for swap in [false, true] {
            let point = |x, y| if swap { (y, x) } else { (x, y) };
            for sign in [-1., 1.] {
                for size in [967., 1199.75, 1200., 1277., 1280.] {
                    let edge = point(0., 720.);
                    let turn = point(-sign * size, 0.);
                    for (own, hand) in [(0, 0), (0, 10), (10, 0), (10, 10), (10, 11), (10, 9)] {
                        let mut jump = armed(point(sign * 1280., 720.), edge);
                        jump.own_stamped(point(sign * 195., 720.), 51, own);
                        // Only the last pair models an already queued displacement.
                        let expected = if (own, hand) == (10, 9) { (0., 0.) } else { turn };
                        assert_eq!(jump.hand_stamped(edge, turn, 55, hand), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn return_jump_real_turn_after_a_sideways_or_outward_hand_report() {
        // The hand actually moved from the posted point. It need not have
        // travelled any farther inwards to prove the post took effect.
        for swap in [false, true] {
            let point = |x, y| if swap { (y, x) } else { (x, y) };
            for sign in [-1., 1.] {
                let edge = point(0., 720.);
                for (dx, dy) in [(0., 2.), (-sign * 2., 0.)] {
                    let mut jump = armed(point(sign * 1280., 720.), edge);
                    jump.own_stamped(point(sign * 50., 720.), 51, 100);
                    let pos = point(sign * 50. + dx, 720. + dy);
                    let hand = point(dx, dy);
                    assert_eq!(jump.hand(pos, hand, 52), hand);
                    let turn = point(-sign * 1200., -dy);
                    assert_eq!(jump.hand_stamped(edge, turn, 53, 99), turn);
                }
            }
        }
    }

    #[test]
    fn return_jump_new_posts_do_not_refresh_an_obsolete_stamp() {
        for delay in [9, 10, 11] {
            let mut jump = armed(OLD, EDGE);
            jump.own_stamped((50., 720.), 51, 100);
            jump.own_stamped((60., 720.), 59, 110);
            let turn = (-1200., 0.);
            let expected = if delay < 10 { (0., 0.) } else { turn };
            assert_eq!(jump.hand_stamped(EDGE, turn, 51 + delay, 99), expected);
        }
    }

    #[test]
    fn return_jump_old_stamp_needs_speed_evidence_for_a_fast_hand() {
        for dx in [3., 30., 60., 120.] {
            for evidence in ["none", "hand", "own"] {
                let mut jump = armed(OLD, EDGE);
                if evidence == "hand" {
                    assert_eq!(jump.hand(EDGE, (dx, 0.), 51), (dx, 0.));
                }
                jump.own_stamped((if evidence == "own" { dx } else { 9. }, 720.), 52, 100);
                let raw = (-1280. + dx, 0.);
                let expected = if evidence == "none" && dx > 30. { raw } else { (0., 0.) };
                assert_eq!(jump.hand_stamped(EDGE, raw, 53, 99), expected, "hand {dx}, {evidence}");
            }
        }
    }

    #[test]
    fn return_jump_late_oblique_placement_on_the_smaller_display() {
        // sqrt(540^2 + 240^2) - 430 is between 160 and 161.
        for n in 1..=5 {
            for dx in [3., 160., 161.] {
                let mut jump = armed((540., 960.), EDGE);
                for t in 1..n {
                    assert_eq!(jump.hand(EDGE, (3., 0.), 50 + t), (3., 0.));
                }
                let raw = (-540. + dx, -240.);
                let expected = if n > 1 && dx > 160. { raw } else { (0., 0.) };
                assert_eq!(jump.hand(EDGE, raw, 50 + n), expected, "report {n}, residual {dx}");
            }
        }
    }

    #[test]
    fn return_jump_the_target_alone_cannot_confirm_a_missing_callback() {
        let mut jump = ReturnJump::default();
        jump.post(Some(OLD), EDGE, 50);
        // Same observation for a real stroke ending at the edge and an
        // unseen placement plus a jump. Do not swallow the real stroke.
        for raw in [(-1280., 0.), (-1277., 0.)] {
            assert_eq!(jump.hand(EDGE, raw, 51), raw);
        }
        jump.post(Some(EDGE), OLD, 52);
        jump.own_at(OLD, 53);
        assert_eq!(jump.hand(OLD, (-1280., 0.), 54), (-1280., 0.));
    }

    #[test]
    fn return_jump_small_screen_late_jump_never_matches_a_mouse_flick() {
        for raw in [-429., -430., -431., -537.] {
            let mut jump = armed((540., 720.), EDGE);
            for n in 1..=2 {
                assert_eq!(jump.hand(EDGE, (3., 0.), 50 + n), (3., 0.));
            }
            let expected = if raw < -430. { 0. } else { raw };
            assert_eq!(jump.hand(EDGE, (raw, 0.), 53), (expected, 0.));
        }
    }

    #[test]
    fn return_jump_exact_earlier_stamp_after_one_or_two_tagged_moves() {
        for delay in [1, 5, 9, 10, 11] {
            for steps in [1, 2] {
                let mut jump = armed(OLD, EDGE);
                jump.own_stamped((50., 720.), 60, 100);
                let prior = if steps == 2 {
                    jump.own_stamped((70., 720.), 61, 110);
                    (50., 720.)
                } else {
                    EDGE
                };
                let now = 59 + steps + delay;
                let mut real = armed(OLD, EDGE);
                real.own_stamped((50., 720.), 60, 100);
                assert_eq!(real.hand_stamped((0., 721.), (-1275., 1.), now, 99), (-1275., 1.));
                let expected = if delay < 10 { (0., 0.) } else { (-1275., 0.) };
                let stamp = if steps == 2 { 109 } else { 99 };
                assert_eq!(jump.hand_stamped(prior, (-1275., 0.), now, stamp), expected);
            }
        }
    }

    #[test]
    fn return_jump_fast_flick_and_jump_with_moving_position_are_indistinguishable() {
        for raw in [-1199.75, -967.5, -1280.] {
            for inward in [1., 24., 200.] {
                let mut jump = armed(OLD, EDGE);
                jump.own((inward, 720.));
                assert_eq!(jump.hand(EDGE, (raw, 0.), 61), (raw, 0.));
            }
        }
        // Without a moving position the same flick remains ambiguous.
        let mut jump = armed(OLD, EDGE);
        assert_eq!(jump.hand(EDGE, (-1199.75, 0.), 55), (0., 0.));
        let mut jump = armed((645., 720.), EDGE);
        assert_eq!(jump.hand(EDGE, (-430., 0.), 55), (-430., 0.));
        assert_eq!(jump.hand(EDGE, (-645., 0.), 56), (0., 0.));
    }

    #[test]
    fn return_jump_corrected_hand_explains_inward_travel_at_different_speeds() {
        for speed in [0.25, 0.5, 1., 2., 3.] {
            let mut jump = armed(OLD, EDGE);
            assert_eq!(jump.hand((10. * speed, 720.), (-1270., 0.), 55), (10., 0.));
        }
        let mut jump = armed(OLD, EDGE);
        assert_eq!(jump.hand((100., 720.), (-1270., 0.), 55), (-1270., 0.));
    }

    #[test]
    fn return_jump_after_an_applied_carry_or_an_already_spent_park() {
        let mut jump = armed(OLD, EDGE);
        jump.own_at((50., 720.), 52);
        for ms in 53..58 {
            assert_eq!(jump.hand((50., 720.), (2., 0.), ms), (2., 0.));
        }
        jump.own_at((60., 720.), 58);
        assert_eq!(jump.hand((60., 720.), (-1278., 0.), 59), (0., 0.));

        for at_park in [false, true] {
            let mut filter = crate::warp::ParkWarpFilter::new();
            filter.note_warp(Some((320., 720.)), OLD, 0);
            let place = if at_park { OLD } else { (320., 720.) };
            let _ = filter.on_grabbed_move(place, 2., 0., 1);
            assert_eq!(filter.pending_jump().is_none(), at_park);
            jump.release(filter.pending_jump());
            jump.post(Some(OLD), EDGE, 50);
            jump.own_at(EDGE, 51);
            let expected = if at_park { 962. } else { 2. };
            assert_eq!(jump.hand(EDGE, (962., 0.), 52), (expected, 0.));
        }
    }

    #[test]
    fn return_jump_one_match_only_even_when_park_is_pending() {
        for dx in [960., -1280., -320.] {
            let mut jump = ReturnJump::default();
            jump.release(Some((960., 0.)));
            jump.post(Some(OLD), EDGE, 50);
            jump.own(EDGE);
            let expected = if dx < 0. { 0. } else { 3. };
            assert_eq!(jump.hand(EDGE, (dx + 3., 0.), 51), (expected, 0.));
            assert_eq!(jump.hand(EDGE, (960., 0.), 52), (960., 0.));
        }
        // Known weakness: an untracked park displacement cannot be removed by its size alone.
        let mut jump = armed(OLD, EDGE);
        assert_eq!(jump.hand(EDGE, (960., 0.), 51), (960., 0.));
    }
}
