//! Deterministic counterpart to the threaded return bench. Use the real Mac
//! filter, repair, focus guard and outgoing motion. Simulate display clamps
//! and a tagged move landing before the next report. No sockets or sleeps.
use seam_core::focus::{FocusAction, FocusSession};
use seam_platform::{
    standstill::{Rect, StandstillRepair, Step},
    warp::ReturnJump,
};
use seam_proto::{FocusState, HostId, Layout, Message, Os, Placement};

type Point = (f64, f64);
const PARK: Point = (1280., 720.);
const MAC: Rect = Rect { x: 0., y: 0., w: 2560., h: 1440. };

struct Return {
    session: FocusSession,
    layout: Layout,
    jump: ReturnJump,
    repair: StandstillRepair,
    cursor: Point,
    first_step: Option<Point>,
    catch_up: Option<Point>,
}

impl Return {
    fn placed(entry: Point, inside: Point, filter: bool, repair: bool) -> Self {
        let mac = HostId::from_u128(1);
        let win = HostId::from_u128(2);
        let (gx, gy) = match entry {
            (0., y) => (-1920, if y > 1080. { 360 } else { 0 }),
            (2559., y) => (2560, if y > 1080. { 360 } else { 0 }),
            (_, 0.) => (0, -1080),
            (_, 1439.) => (0, 1440),
            _ => panic!("entry must be on the border"),
        };
        let layout = Layout::new(1, mac, vec![
            Placement { host: mac, display_id: 1, gx: 0, gy: 0, w: 2560, h: 1440 },
            Placement { host: win, display_id: 2, gx, gy, w: 1920, h: 1080 },
        ]);
        let mut session = FocusSession::new(mac, Os::MacOs);
        let grant = session.on_focus_grant_at(FocusState::new(mac, 5), 1, entry.0, entry.1, 0);
        assert!(matches!(grant.last(), Some(FocusAction::WarpLocal { .. })));
        let mut jump = ReturnJump::default();
        if filter {
            jump.post(Some(PARK), entry, 0);
            jump.own_stamped(entry, 0, 1);
            jump.own_stamped(inside, 1, 2);
        }
        let mut watcher = StandstillRepair::new();
        if repair {
            watcher.arm(0);
            watcher.on_own_move(entry);
            watcher.on_own_move(inside);
        }
        session.set_injected_cursor(mac, 1, inside.0, inside.1);
        Self { session, layout, jump, repair: watcher, cursor: inside, first_step: None, catch_up: None }
    }

    fn report(&mut self, at: Point, raw: Point, ms: u64) {
        self.report_stamped(at, raw, ms, ms + 1);
    }

    fn report_stamped(&mut self, at: Point, raw: Point, ms: u64, stamp: u64) {
        let (dx, dy) = self.jump.hand_stamped(at, raw, ms, stamp);
        if (dx, dy) == (0., 0.) {
            return;
        }
        match self.repair.on_hand_report(at, dx, dy, &[MAC], ms) {
            Step::Carry { dx, dy } => self.carry(at, dx, dy, ms),
            Step::Pass | Step::Reassociate => self.deliver(at, dx, dy, ms),
            Step::CatchUp { dx: owed_x, dy: owed_y } => {
                // The following report reaches focus first. Catch up from
                // its absolute place only if the Mac still owns the cursor.
                self.deliver(at, dx, dy, ms);
                if self.session.is_focus() {
                    assert!(self.catch_up.replace((owed_x, owed_y)).is_none());
                    self.carry(at, owed_x, owed_y, ms);
                }
            }
        }
    }

    fn carry(&mut self, at: Point, dx: f64, dy: f64, ms: u64) {
        let to = ((at.0 + dx).clamp(0., 2559.), (at.1 + dy).clamp(0., 1439.));
        self.jump.own_stamped(to, ms, ms + 1);
        self.repair.on_own_move(to);
        self.deliver(to, dx, dy, ms);
    }

    fn deliver(&mut self, (x, y): Point, dx: f64, dy: f64, ms: u64) {
        self.cursor = (x, y);
        let (_, actions) = self.session.on_local_move_at(&self.layout, Some(1), x, y, dx, dy, ms, |_| true);
        for action in actions {
            if let FocusAction::SendTcp { message: Message::Motion(m), .. } = action {
                assert_eq!(m.seq, 1);
                self.first_step = Some((m.cum_dx, m.cum_dy));
            }
        }
    }
}

const EDGES: [(Point, Point); 4] = [
    ((0., 720.), (1., 0.)),
    ((2559., 720.), (-1., 0.)),
    ((1280., 0.), (0., 1.)),
    ((1280., 1439.), (0., -1.)),
];

fn shifted(at: Point, direction: Point, units: f64) -> Point {
    (at.0 + direction.0 * units, at.1 + direction.1 * units)
}

#[test]
fn return_placement_counts_leave_pinned_reports_and_real_turns_unchanged() {
    for (entry, inward) in EDGES {
        let inside = shifted(entry, inward, 50.);
        let turn = shifted((0., 0.), inward, if inward.0 == 0. { -717. } else { -1279. });
        for pinned in [false, true] {
            for filter in [false, true] {
                let play = |observe| {
                    let mut run = Return::placed(entry, inside, filter, true);
                    let counts = seam_platform::warp::crossing::Placement::default();
                    if observe {
                        counts.arm();
                        counts.posting(true);
                        counts.own();
                        counts.posting(false);
                        counts.own();
                    }
                    for n in 1..=5 {
                        let raw = if n == 1 { turn } else { shifted((0., 0.), inward, 3.) };
                        counts.hand(raw.0, raw.1);
                        run.report(if pinned { inside } else { entry }, raw, n + 4);
                        if !run.session.is_focus() {
                            break;
                        }
                    }
                    assert_eq!(counts.close(), observe.then_some([0, 0, 1]));
                    (run.cursor, run.session.is_focus(), run.first_step, run.catch_up)
                };
                assert_eq!(play(true), play(false));
            }
        }
    }
}

#[test]
fn return_placement_delayed_report_then_deliberate_reversal() {
    let mut crossed = [0; 2];
    for (entry, inward) in EDGES {
        let inside = shifted(entry, inward, 50.);
        let size = if inward.0 == 0. { 607. } else { 1200. };
        let turn = shifted((0., 0.), inward, -size);
        for filter in [false, true] {
            let mut run = Return::placed(entry, inside, filter, true);
            // Created before the inward post (stamp 2), delivered after it.
            run.report_stamped(entry, shifted((0., 0.), inward, 3.), 2, 1);
            assert!(run.session.is_focus());
            run.report(entry, turn, 5);
            if !run.session.is_focus() {
                crossed[usize::from(filter)] += 1;
                // Both sessions received the delayed location at the edge.
                assert_eq!(run.first_step, Some(turn));
            }
        }
    }
    println!("delayed +3 then reversal, crossings out of four off/on {crossed:?}");
    assert_eq!(crossed, [4, 4]);
}

#[test]
fn return_placement_experimental_filter_can_delay_carry_and_catch_up() {
    for (entry, inward) in EDGES {
        let inside = shifted(entry, inward, 50.);
        let hand = shifted((0., 0.), inward, 3.);
        // (total travel, CatchUp). With A explicitly enabled, dropping a
        // stationary report can miss the repair threshold. Pin the cost of
        // this experiment separately from the clean travel it must preserve.
        for (standing, follows, clean, contaminated) in [
            (5, false, (15., None), (0., None)),
            (3, true, (12., Some(9.)), (3., None)),
            (4, true, (15., Some(12.)), (12., Some(9.))),
            (5, true, (18., None), (15., Some(12.))),
        ] {
            for bad in 0..=standing {
                let mut run = Return::placed(entry, inside, true, true);
                for n in 1..=standing {
                    let raw = if n == bad { (entry.0 - PARK.0 + hand.0, entry.1 - PARK.1 + hand.1) } else { hand };
                    run.report(inside, raw, n + 1);
                    assert!(run.session.is_focus());
                }
                if follows {
                    run.report(shifted(run.cursor, inward, 3.), hand, standing + 2);
                }
                let (travel, owed) = if bad == 0 { clean } else { contaminated };
                assert_eq!(run.cursor, shifted(inside, inward, travel));
                assert_eq!(run.catch_up, owed.map(|n| shifted((0., 0.), inward, n)));
                assert!(run.session.is_focus());
            }
        }
    }
}

#[test]
fn return_placement_no_inferred_turn_at_a_pinned_entry() {
    for (entry, inward) in EDGES {
        let hand = shifted((0., 0.), inward, 3.);
        for contaminated in [false, true] {
            let mut run = Return::placed(entry, entry, true, true);
            for n in 1..=5 {
                let raw = if contaminated && n == 3 {
                    (entry.0 - PARK.0 + hand.0, entry.1 - PARK.1 + hand.1)
                } else {
                    hand
                };
                run.report(entry, raw, n + 1);
            }
            // Without any inward post, an outward stroke clamped here is
            // indistinguishable. The five-report carry can still be lost.
            assert_eq!(run.cursor, if contaminated { entry } else { shifted(entry, inward, 15.) });
            assert!(run.session.is_focus());
        }
    }
}

#[test]
fn return_placement_first_five_reports_with_and_without_the_jump() {
    let mut exits = [0; 2];
    let mut cases = 0;
    for (edge, inward) in [(0., 1.), (2559., -1.)] {
        for y in [100., 720., 1300.] {
            let entry = (edge, y);
            for own in [10., 50., 100., 195.] {
                let inside = (edge + inward * own, y);
                for repair in [false, true] {
                    for bad in 1..=5 {
                        cases += 1;
                        for contaminated in [false, true] {
                            for filter in [false, true] {
                                let mut run = Return::placed(entry, inside, filter, repair);
                                for n in 1..=12 {
                                    let mut raw = (inward * 3., 0.);
                                    if contaminated && n == bad {
                                        raw.0 += edge - PARK.0;
                                        raw.1 += y - PARK.1;
                                    }
                                    run.report(run.cursor, raw, n + 1);
                                    if !run.session.is_focus() {
                                        break;
                                    }
                                }
                                if contaminated {
                                    exits[usize::from(filter)] += usize::from(!run.session.is_focus());
                                    if !filter {
                                        assert_eq!(!run.session.is_focus(), repair && y == 720.);
                                        continue;
                                    }
                                }
                                assert!(run.session.is_focus(), "{entry:?} {own} {repair} {bad}");
                                assert_eq!(run.first_step, None);
                                let distance = match (repair, contaminated) {
                                    (false, _) => 0.,
                                    (true, true) => 33.,
                                    (true, false) => 36.,
                                };
                                assert_eq!(run.cursor, (inside.0 + inward * distance, y));
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases, 240);
    assert_eq!(exits, [40, 0]);
    println!("simulated exits in {cases} contaminated returns, filter off/on {exits:?}");
}

#[test]
fn return_placement_first_step_is_a_remainder_not_the_raw_jump() {
    // Shape the old first step by varying travel already used on the Mac.
    // On the fifth report the hand turns out by 21, leaving the cursor 1
    // inside in the largest case. Only the leftward placement is spurious.
    for size in [607., 852., 967., 1189., 1200., 1279.] {
        let inside = (1280. - size + 9., 720.);
        for filter in [false, true] {
            let mut run = Return::placed((0., 720.), inside, filter, true);
            for n in 2..6 {
                run.report(inside, (3., 0.), n);
            }
            run.report(inside, (-1280. - 21., 0.), 6);
            assert_eq!(run.first_step, (!filter).then_some((-size, 0.)));
            assert_eq!(run.session.is_focus(), filter);
            if filter {
                assert_eq!(run.cursor, (inside.0 - 9., 720.));
            }
        }
    }
}

#[test]
fn return_placement_real_reversals_keep_the_first_step_on_both_axes() {
    for vertical in [false, true] {
        let xy = |n, t| if vertical { (t, n) } else { (n, t) };
        let (far, middle) = if vertical { (1439., 1280.) } else { (2559., 720.) };
        for (edge, out) in [(0., -1.), (far, 1.)] {
            let entry = xy(edge, middle);
            let inside = xy(edge - out * 50., middle);
            for size in [430., 607., 719., 852., 967., 1199.75, 1200., 1279.] {
                for sideways in [0., 2.] {
                    for filter in [false, true] {
                        let mut run = Return::placed(entry, inside, filter, true);
                        if sideways != 0. {
                            run.report(xy(edge - out * 50., middle + sideways), xy(0., sideways), 2);
                        }
                        run.report(entry, xy(out * size, -sideways), 5);
                        assert!(!run.session.is_focus());
                        assert_eq!(run.first_step, Some(xy(out * (size - 50.), 0.)));
                    }
                }
            }
        }
    }
}
