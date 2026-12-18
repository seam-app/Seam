use super::*;
use seam_proto::Placement;

fn ms(v: u64) -> Duration {
    Duration::from_millis(v)
}

fn display(id: u32, local_x: i32, width: u32, height: u32, scale: f32) -> DisplayInfo {
    DisplayInfo {
        id,
        name: format!("Display {id}"),
        local_x,
        local_y: 0,
        width,
        height,
        scale,
        primary: id == 1,
    }
}

fn stage() -> CueStage {
    let mut stage = CueStage::new();
    stage.handle(CueEvent::Screens(vec![display(1, 0, 1920, 1080, 1.0), display(2, -2560, 2560, 1440, 1.5)]), ms(0));
    stage.handle(CueEvent::Enabled(true), ms(0));
    stage
}

fn point(x: f64, y: f64) -> CuePlace {
    CuePlace::Point { x, y }
}

fn arrived(display_id: u32, place: CuePlace) -> CueEvent {
    CueEvent::Arrived { display_id, place }
}

fn notice(text: &str) -> CueEvent {
    CueEvent::Notice { icon: CueIcon::Refused, text: text.into(), display_id: None }
}

#[test]
fn nothing_shows_until_the_option_is_on() {
    let mut stage = CueStage::new();
    stage.handle(CueEvent::Screens(vec![display(1, 0, 1920, 1080, 1.0)]), ms(0));
    stage.handle(arrived(1, point(5.0, 5.0)), ms(1));
    stage.handle(notice("x"), ms(2));
    assert_eq!(stage.light(ms(3)), None);
    assert!(stage.live().is_none());
}

#[test]
fn an_arrival_rises_fast_spreads_and_ends_well_under_a_second() {
    let mut stage = stage();
    stage.handle(arrived(1, point(100.0, 100.0)), ms(1000));
    let lights: Vec<CueLight> = (0..720).map(|t| stage.light(ms(1000 + t)).expect("alive")).collect();
    assert_eq!(lights[0].opacity, 0.0);
    assert!(lights[100].opacity > 0.99, "{:?}", lights[100]);
    assert!(lights[200].opacity > 0.99, "{:?}", lights[200]);
    assert!(lights.windows(2).all(|p| p[1].spread >= p[0].spread), "the light never shrinks");
    let top = lights.iter().position(|l| l.opacity == 1.0).expect("full light");
    assert!(lights[top..].windows(2).all(|p| p[1].opacity <= p[0].opacity + 1e-5), "it fades once, without a pulse");
    assert!(lights.windows(2).all(|p| (p[1].opacity - p[0].opacity).abs() < 0.03), "no jump in brightness");
    assert!(lights[719].opacity < 0.01);
    assert_eq!(stage.light(ms(1720)), None);
    assert!(stage.live().is_none());
    const { assert!(ARRIVAL_LIFE.as_millis() < 1000) };
}

#[test]
fn a_new_cue_replaces_the_old_one() {
    let mut stage = stage();
    let mut last = 0;
    for i in 0..50u64 {
        stage.handle(arrived(1 + (i % 2) as u32, point(i as f64 * 30.0, 5.0)), ms(i * 10));
        let id = stage.live().expect("live").id;
        assert!(id > last);
        last = id;
    }
    assert!(stage.light(ms(490 + 719)).is_some());
    assert_eq!(stage.light(ms(490 + 720)), None, "fifty cues last as long as the last one");
}

#[test]
fn a_cue_at_the_same_spot_takes_over_the_light_and_elsewhere_starts_dark() {
    let mut stage = stage();
    stage.handle(arrived(1, point(100.0, 100.0)), ms(0));
    let before = stage.light(ms(150)).unwrap();
    stage.handle(arrived(1, point(110.0, 95.0)), ms(150));
    assert_eq!(stage.light(ms(150)).unwrap(), before, "no blink");
    stage.handle(arrived(1, point(600.0, 95.0)), ms(160));
    assert_eq!(stage.light(ms(160)).unwrap().opacity, 0.0);
    // Same numbers, another display.
    stage.light(ms(260));
    stage.handle(arrived(2, point(600.0, 95.0)), ms(260));
    assert_eq!(stage.light(ms(260)).unwrap().opacity, 0.0);
}

#[test]
fn leaving_ends_the_arrival_quickly_but_not_a_message() {
    let mut stage = stage();
    stage.handle(arrived(1, point(1.0, 1.0)), ms(0));
    let before = stage.light(ms(150)).unwrap();
    stage.handle(CueEvent::Left, ms(150));
    assert_eq!(stage.light(ms(150)).unwrap(), before);
    // A second "left" does not start the fade again.
    stage.handle(CueEvent::Left, ms(250));
    assert!(stage.light(ms(269)).is_some());
    assert_eq!(stage.light(ms(270)), None);

    stage.handle(notice("Mac is asleep"), ms(1000));
    stage.handle(CueEvent::Left, ms(1100));
    assert!(stage.light(ms(2800)).is_some());
    assert_eq!(stage.light(ms(2900)), None);
}

#[test]
fn leaving_before_any_light_ends_the_arrival_at_once() {
    let mut stage = stage();
    stage.handle(arrived(1, point(1.0, 1.0)), ms(100));
    stage.handle(CueEvent::Left, ms(100));
    assert_eq!(stage.light(ms(100)), None);
    assert!(stage.live().is_none());
}

#[test]
fn unplugging_or_changing_the_display_ends_its_cue_only() {
    let one = display(1, 0, 1920, 1080, 1.0);
    let two = display(2, -2560, 2560, 1440, 1.5);
    let mut stage = stage();
    stage.handle(arrived(2, point(1.0, 1.0)), ms(0));
    stage.handle(CueEvent::Screens(vec![two.clone(), one.clone()]), ms(10));
    assert!(stage.light(ms(10)).is_some(), "the same displays in another order");
    stage.handle(CueEvent::Screens(vec![one.clone()]), ms(20));
    assert_eq!(stage.light(ms(20)), None);
    stage.handle(arrived(2, point(1.0, 1.0)), ms(30));
    assert_eq!(stage.light(ms(30)), None, "that display is gone");

    stage.handle(arrived(1, point(1.0, 1.0)), ms(40));
    stage.handle(CueEvent::Screens(vec![DisplayInfo { scale: 2.0, ..one }, two]), ms(50));
    assert_eq!(stage.light(ms(50)), None, "its scale changed, so the picture no longer fits");
}

#[test]
fn off_and_clear_end_everything_at_once() {
    for end in [CueEvent::Enabled(false), CueEvent::Clear] {
        for start in [arrived(1, point(1.0, 1.0)), notice("x")] {
            let mut stage = stage();
            stage.handle(start, ms(0));
            assert!(stage.light(ms(100)).is_some());
            stage.handle(end.clone(), ms(100));
            assert_eq!(stage.light(ms(100)), None);
        }
    }
}

#[test]
fn a_message_goes_to_the_display_with_the_cursor_or_to_the_main_one() {
    let at = |display_id| {
        let mut stage = stage();
        stage.handle(CueEvent::Notice { icon: CueIcon::Pinned, text: "x".into(), display_id }, ms(0));
        stage.live().unwrap().screen.id
    };
    assert_eq!(at(Some(2)), 2);
    assert_eq!(at(None), 1);
    assert_eq!(at(Some(77)), 1);
}

#[test]
fn places_outside_the_display_are_brought_inside() {
    let mut stage = stage();
    stage.handle(arrived(1, point(-50.0, 5000.0)), ms(0));
    assert_eq!(stage.live().unwrap().subject, CueSubject::Arrival(point(0.0, 1080.0)));
    stage.handle(arrived(1, CuePlace::Edge { edge: Edge::Left, at: f64::NAN }), ms(0));
    assert_eq!(stage.live().unwrap().subject, CueSubject::Arrival(CuePlace::Edge { edge: Edge::Left, at: 540.0 }));
}

#[test]
fn time_that_stands_still_or_goes_back_does_no_harm() {
    let mut stage = stage();
    stage.handle(arrived(1, point(1.0, 1.0)), ms(500));
    assert!(stage.light(ms(400)).is_some());
    assert_eq!(stage.light(ms(u64::from(u32::MAX))), None);
}

#[test]
fn keyframes_tell_the_same_story_and_end_dark() {
    let mut stage = stage();
    for event in [arrived(1, point(1.0, 1.0)), notice("x")] {
        stage.handle(event, ms(0));
        let live = stage.live().unwrap().clone();
        let frames = live.keyframes();
        assert_eq!(frames[0].0, 0);
        assert!(frames.windows(2).all(|p| p[0].0 < p[1].0));
        let last = *frames.last().unwrap();
        assert_eq!((last.0, last.1.opacity), (live.life().as_millis() as u32, 0.0));
        assert!(frames.iter().any(|f| f.1.opacity > 0.99));
    }
}

// --- Where the cursor came in -------------------------------------------------------------

fn placed(host: HostId, display_id: u32, x: i32, y: i32, w: u32, h: u32) -> Placement {
    Placement { host, display_id, gx: x, gy: y, w, h }
}

fn layout(placements: Vec<Placement>) -> Layout {
    Layout { version: 1, updated_by: HostId::nil(), placements, host_locks: Default::default() }
}

#[test]
fn a_crossing_glows_on_the_edge_it_came_through() {
    let (me, left, above) = (HostId::new_v4(), HostId::new_v4(), HostId::new_v4());
    let layout = layout(vec![
        placed(me, 1, 0, 0, 1920, 1080),
        placed(left, 1, -1440, 0, 1440, 900),
        placed(above, 1, 0, -1000, 1920, 1000),
    ]);
    let at = |from, x, y| arrival_place(&layout, me, from, 1, x, y);
    assert_eq!(at(left, 0.0, 500.0), CuePlace::Edge { edge: Edge::Left, at: 500.0 });
    assert_eq!(at(above, 700.0, 0.0), CuePlace::Edge { edge: Edge::Top, at: 700.0 });
    // In the corner the computer it came from decides.
    assert_eq!(at(left, 0.0, 0.0), CuePlace::Edge { edge: Edge::Left, at: 0.0 });
    assert_eq!(at(above, 0.0, 0.0), CuePlace::Edge { edge: Edge::Top, at: 0.0 });
    // Nobody is to the right, and the middle is no edge.
    assert_eq!(at(left, 1919.0, 500.0), point(1919.0, 500.0));
    assert_eq!(at(left, 900.0, 500.0), point(900.0, 500.0));
    // Beside the neighbour there is nothing to come from.
    assert_eq!(at(left, 0.0, 1000.0), point(0.0, 1000.0));
    // A display the layout does not know.
    assert_eq!(arrival_place(&layout, me, left, 9, 0.0, 500.0), point(0.0, 500.0));
}

#[test]
fn far_edges_count_with_monitors_of_this_computer_left_and_above() {
    let (me, right) = (HostId::new_v4(), HostId::new_v4());
    let layout = layout(vec![
        placed(me, 1, 0, 0, 1920, 1080),
        placed(me, 2, -2560, -300, 2560, 1440),
        placed(right, 1, 1920, 0, 1440, 900),
    ]);
    assert_eq!(arrival_place(&layout, me, right, 1, 1919.0, 80.0), CuePlace::Edge { edge: Edge::Right, at: 80.0 });
    // The edge between two monitors of one computer is not a crossing.
    assert_eq!(arrival_place(&layout, me, right, 2, 2559.0, 700.0), point(2559.0, 700.0));
}

// --- Words --------------------------------------------------------------------------------

#[test]
fn messages_name_the_computer_and_the_reason() {
    let text = |code, state| refusal_text(code, "Studio Mac", state).unwrap();
    assert_eq!(text("jump:unavailable", CueHostState::Asleep), "Studio Mac is asleep");
    assert_eq!(text("stay:unavailable", CueHostState::Offline), "Studio Mac is not connected");
    assert_eq!(text("jump:unavailable", CueHostState::Busy), "Studio Mac can’t take the pointer now");
    for code in ["jump:noComputer", "jump:noBack", "jump:alone", "jump:drag", "jump:noCapture", "stay:old", "stay:notDriving", "clipboard:old", "clipboard:notDriving"] {
        assert!(text(code, CueHostState::Busy).chars().count() <= 48, "{code} stays short");
    }
    assert_eq!(text("clipboard:unavailable", CueHostState::Asleep), "Studio Mac is asleep");
    assert_eq!(text("clipboard:unavailable", CueHostState::Busy), "Can’t reach Studio Mac");
    assert_eq!(text("stay:unavailable", CueHostState::Busy), "Can’t reach Studio Mac");
    assert_eq!(refusal_text("link:lost", "x", CueHostState::Busy), None);
    assert_eq!(stay_text(Some("Studio Mac")), "The pointer stays on Studio Mac");
    assert_eq!(stay_text(None), "The pointer can cross again");
}

#[test]
fn names_from_other_computers_are_made_safe_and_short() {
    assert_eq!(short_name("  a\nb\u{7}  "), "a b");
    assert_eq!(short_name("\n"), "That computer");
    let long = short_name(&"ї".repeat(200));
    assert_eq!(long.chars().count(), MAX_NAME);
    assert!(long.ends_with('…'));
}

// --- Stress -------------------------------------------------------------------------------

/// Small, seeded and the same everywhere; `SEAM_STRESS_SEED` repeats a failure.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn random_screens(rng: &mut Rng) -> Vec<DisplayInfo> {
    let scales = [1.0, 1.25, 1.5, 1.75, 2.0, 3.0];
    let sizes = [(1920, 1080), (1440, 900), (2560, 1440), (1080, 1920), (320, 200), (37, 11)];
    let mut screens = Vec::new();
    for id in 1..=4 {
        if rng.below(4) != 0 {
            let (w, h) = sizes[rng.below(6) as usize];
            screens.push(display(id, rng.below(8000) as i32 - 4000, w, h, scales[rng.below(6) as usize]));
        }
    }
    if rng.below(40) == 0 {
        screens.push(DisplayInfo { width: 0, ..display(9, 0, 0, 0, 1.0) });
        screens.push(DisplayInfo { scale: f32::NAN, ..display(8, 0, 800, 600, 1.0) });
    }
    screens
}

#[test]
fn random_storms_leave_at_most_one_cue_and_it_always_ends() {
    let seed = std::env::var("SEAM_STRESS_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or_else(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as u64 | 1
    });
    println!("SEAM_STRESS_SEED={seed}");
    let mut rng = Rng(seed);
    let mut stage = CueStage::new();
    let (mut now, mut on, mut pixels) = (0u64, false, Vec::new());
    let (mut shown, mut painted) = (0u32, 0u32);
    for step in 0..200_000u32 {
        let context = || format!("seed {seed}, step {step}");
        let before = stage.live().map(|l| l.id);
        let now_before = now;
        now += [0, 1, 3, 10, 40, 300][rng.below(6) as usize];
        let edge = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom][rng.below(4) as usize];
        let at = rng.below(4000) as f64 - 500.0;
        let event = match rng.below(20) {
            0..=6 => arrived(rng.below(5) as u32, CuePlace::Edge { edge, at }),
            7..=10 => arrived(rng.below(5) as u32, point(at, rng.below(3000) as f64 - 500.0)),
            11..=13 => CueEvent::Left,
            14..=15 => CueEvent::Notice {
                icon: CueIcon::Refused,
                text: format!("{}", rng.below(3)),
                display_id: Some(rng.below(5) as u32),
            },
            16..=17 => CueEvent::Screens(random_screens(&mut rng)),
            18 => CueEvent::Clear,
            _ => CueEvent::Enabled(rng.below(3) != 0),
        };
        if let CueEvent::Enabled(v) = event {
            on = v;
        }
        stage.handle(event, ms(now));
        let light = stage.light(ms(now));
        assert_eq!(light.is_some(), stage.live().is_some(), "{}", context());
        let Some(light) = light else { continue };
        assert!(on, "a cue while the option is off: {}", context());
        assert!((0.0..=1.0).contains(&light.opacity) && (0.0..=1.0).contains(&light.spread), "{light:?} {}", context());
        let live = stage.live().unwrap().clone();
        assert!(stage.screens().contains(&live.screen), "{}", context());
        assert!(before.is_none_or(|id| live.id >= id), "{}", context());
        if before != Some(live.id) {
            shown += 1;
        }
        // Whatever happened, with no further event it ends within its own life.
        let mut later = stage_at(&stage);
        assert_eq!(later.light(ms(now) + live.life()), None, "{}", context());
        assert!(now_before <= now);
        if step % 211 == 0 {
            painted += 1;
            let picture = match live.subject {
                CueSubject::Arrival(place) => CuePicture::arrival(&live.screen, place),
                CueSubject::Notice { icon, .. } => {
                    let mask = TextMask { w: 60, h: 12, coverage: vec![128; 720] };
                    match CuePicture::notice(&live.screen, icon, mask) {
                        Some(picture) => picture,
                        None => continue,
                    }
                }
            };
            picture.paint(light.spread, &mut pixels);
            paint::tests::check_picture(&picture, &live.screen, &pixels, &context());
        }
    }
    assert!(shown > 10_000 && painted > 100, "the storm must show something: {shown} cues, {painted} pictures");
    println!("{shown} cues, {painted} pictures checked");
}

fn stage_at(stage: &CueStage) -> CueStage {
    CueStage { enabled: stage.enabled, screens: stage.screens.clone(), live: stage.live.clone(), last_id: stage.last_id }
}
