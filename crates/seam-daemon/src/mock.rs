use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use seam_audio::mock::{MockAudioBackend, MockAudioHandle};
use seam_clipboard::MockClipboard;
#[cfg(feature = "input-bench")]
use seam_net::input_trace::{self, Stage};
use seam_platform::standstill::{self, ReturnRow, ReturnWatch, StandstillRepair, Step, WatchEnd};
use seam_platform::warp::ParkWarpFilter;
use seam_platform::{
    BlockedEdge, Capture, CapturedEvent, DisplayPosition, Displays, Inject, MoveOutcome,
    PermissionStatus,
};
use seam_proto::{Button, DisplayInfo, Os, ScrollEvent};

use crate::engine::PlatformBackend;

mod cue;
pub use cue::{MockCueMode, MockCueScreen, ShownCue};

/// An input event recorded by [`MockPlatform`]'s [`Inject`] implementation.
#[derive(Debug, Clone, PartialEq)]
pub enum InjectedEvent {
    MoveRel { dx: f64, dy: f64 },
    MoveAbs { display_id: u32, x: f64, y: f64 },
    Button { button: Button, down: bool },
    Wheel { dx: f64, dy: f64, precise: bool },
    Scroll(ScrollEvent),
    Key { usage: u16, down: bool },
    KeyRepeat { usage: u16 },
    /// The engine asked the system to lock the screen.
    LockScreen,
}

type CaptureSink = Box<dyn FnMut(CapturedEvent) -> bool + Send>;

/// How the simulated operating system treats the pointer around a cursor park. Without a model
/// the mock is idealised: events go straight to the engine and a grab only sets a flag.
///
/// With one, [`MockHandle::hid`] plays a hardware report through what the real system and the
/// real platform backend do with it: where the cursor ends up, whether the event reaches the
/// engine, and with which delta.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsPointerModel {
    /// The cursor moves before the event tap sees the event, also when the tap swallows it. The
    /// reported delta is the device's own, not shortened at a screen border. A grab parks the
    /// hidden cursor at the centre of the largest display with a warp.
    MacOs { warp: MacWarp, filter: MacFilter },
    /// The low-level hook sees a move before it is applied and can refuse it. A grab parks the
    /// hidden cursor at the centre of the primary display; deltas are measured from there.
    /// With `stale_sample` the first hardware sample after a park was computed from the old
    /// position. The hook has to recognise it (`seam_platform::warp::sample_from_before_move`,
    /// the rule the real hook applies): recognised, it is dropped; taken for motion from the
    /// park point, it carries the distance from the border to the park on top of the hand's.
    Windows { stale_sample: bool },
}

/// What macOS does to hardware events after `CGWarpMouseCursorPosition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacWarp {
    /// The next hardware event carries the warp displacement on top of the hand's motion.
    JumpInNextEvent,
    /// As above, but first no hardware event arrives for 250 ms (the local events suppression
    /// interval), as if clearing it had no effect.
    HeldThenJump,
    /// The warp leaves no trace in later events.
    NoJump,
}

/// Which rule stands between the simulated macOS and the engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacFilter {
    /// The code the macOS backend runs: `seam_platform::warp::ParkWarpFilter`.
    Current,
    /// The rule of 0.8.3 and earlier, kept to prove that the crossing bench catches the bug it
    /// was built for: an event at the park point is dropped when its delta matches the warp
    /// displacement to within 4 points, for 60 ms after the warp. Anything else passes whole.
    Rule083,
}

const MAC_SUPPRESSION: Duration = Duration::from_millis(250);

/// An ASSUMPTION about macOS, not a measurement: what makes the cursor stand still at the border
/// when it comes home (reported on real computers on 2026-12-22, cause not proven). After a
/// release the cursor does not move for reports of the hand: they arrive with the hand's delta
/// and all carry the place where the cursor is. Moves of the injector do move it. The normal
/// model has none of this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MacStandstill {
    /// Until the hand's reports pause for [`MAC_GESTURE_PAUSE`], as the owner describes it
    /// ("I have to stop moving altogether"). Associating mouse and cursor again does not help.
    UntilPause,
    /// Until 250 ms after the park warp, as if clearing the suppression interval had no
    /// effect. Associating mouse and cursor again ends it (Wine reports this for some versions).
    Interval,
}

/// The pause of the hand that ends [`MacStandstill::UntilPause`].
const MAC_GESTURE_PAUSE: Duration = Duration::from_millis(50);

/// A park warp: when it happened, from where and to where (global points).
#[derive(Clone, Copy)]
struct Warp {
    at: Instant,
    from: (f64, f64),
    park: (f64, f64),
}

struct OsPointer {
    model: OsPointerModel,
    started: Instant,
    /// Where the hidden cursor is parked while grabbed.
    parked: Option<(u32, f64, f64)>,
    /// What macOS will add to the next hardware event.
    owed_jump: (f64, f64),
    held_until: Option<Instant>,
    filter: ParkWarpFilter,
    last_warp: Option<Warp>,
    stale_next: bool,
    /// Windows: where the cursor was when it was parked (global units).
    parked_from: (f64, f64),
    /// Windows: the hand's last report and when, as the hook remembers it.
    last_hand: Option<(f64, f64, u64)>,
    /// Windows: the hook recognises a leftover sample as 0.8.0 to 0.8.6-beta.2 did.
    old_stale_rule: bool,
    /// Hand travel the simulated system itself never delivered.
    swallowed: (f64, f64),
    /// Released from a grab and not placed anywhere since: the cursor still sits at the park
    /// point, now visible.
    resting_at_park: bool,
    driven_from_park: u64,
    /// macOS: the assumed fault, if this computer has it.
    standstill: Option<MacStandstill>,
    /// macOS: the cursor does not move for the hand's reports right now.
    standing: bool,
    /// macOS: mouse and cursor were associated again since the last release.
    reassociated: bool,
    /// When the hand's last report came.
    last_hid: Option<Instant>,
    /// macOS: the code the backend runs against a standing cursor.
    repair: StandstillRepair,
    /// Tests: `false` leaves the standing cursor alone, to prove that the bench catches it.
    repair_on: bool,
    /// How often the repair did anything at all.
    repair_steps: u64,
    /// macOS, tests: the hand holds a mouse button, so its reports are drags.
    button_held: bool,
    /// macOS: the row of `cursor-return.tsv` for the last release, and the finished rows.
    watch: ReturnWatch,
    rows: Vec<ReturnRow>,
}

impl OsPointer {
    fn now_ms(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started).as_millis() as u64 + 1
    }

    fn park(&mut self, displays: &[DisplayInfo], cursor: &mut (u32, f64, f64), now: Instant) {
        if self.parked.is_some() {
            return;
        }
        let mac = matches!(self.model, OsPointerModel::MacOs { .. });
        let Some(target) = displays
            .iter()
            .filter(|d| d.width > 0 && d.height > 0)
            .max_by_key(|d| (if mac { u64::from(d.width) * u64::from(d.height) } else { 0 }, d.primary))
        else {
            return;
        };
        let park = (
            target.id,
            (f64::from(target.width) * 0.5).floor(),
            (f64::from(target.height) * 0.5).floor(),
        );
        let from = global_point(displays, *cursor);
        let to = global_point(displays, park);
        match self.model {
            OsPointerModel::MacOs { warp, .. } => {
                if warp != MacWarp::NoJump {
                    self.owed_jump.0 += to.0 - from.0;
                    self.owed_jump.1 += to.1 - from.1;
                }
                if warp == MacWarp::HeldThenJump {
                    self.held_until = Some(now + MAC_SUPPRESSION);
                }
                let now_ms = self.now_ms(now);
                self.filter.begin_grab();
                self.filter.note_warp(Some(from), to, now_ms);
                self.last_warp = Some(Warp { at: now, from, park: to });
            }
            OsPointerModel::Windows { stale_sample } => {
                self.stale_next = stale_sample;
                self.parked_from = from;
            }
        }
        *cursor = park;
        self.parked = Some(park);
        self.resting_at_park = false;
        self.standing = false;
        self.repair.end(standstill::End::NewGrab);
        self.finish_watch(WatchEnd::NewGrab, now);
    }

    fn finish_watch(&mut self, how: WatchEnd, now: Instant) {
        let now_ms = self.now_ms(now);
        self.rows.extend(self.watch.finish(how, now_ms, &self.repair));
    }

    fn release(&mut self, now: Instant) {
        if self.parked.take().is_some() {
            self.resting_at_park = true;
            self.owed_jump = (0.0, 0.0);
            self.held_until = None;
            self.stale_next = false;
            if matches!(self.model, OsPointerModel::MacOs { .. }) {
                self.standing = self.standstill.is_some();
                self.reassociated = false;
                // The repair of the release before must not speak for this one.
                self.repair = StandstillRepair::new();
                if self.repair_on {
                    self.repair.arm(self.now_ms(now));
                }
                let unix_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                let since_warp = self
                    .last_warp
                    .map(|warp| now.saturating_duration_since(warp.at).as_millis() as u64);
                self.watch.open(self.now_ms(now), unix_ms, since_warp, None);
                if self.button_held {
                    // As the tap: a release in the middle of a drag leads to no repair.
                    self.repair.on_button();
                    self.watch.on_button();
                }
            }
        }
    }

    /// macOS: whether the cursor still stands for a report of the hand that comes at `now`,
    /// `gap` after the one before it.
    fn still_standing(&mut self, now: Instant, gap: Option<Duration>) -> bool {
        if self.standing {
            self.standing = match self.standstill {
                Some(MacStandstill::UntilPause) => gap.is_none_or(|gap| gap < MAC_GESTURE_PAUSE),
                Some(MacStandstill::Interval) => {
                    !self.reassociated
                        && self.last_warp.is_some_and(|warp| now < warp.at + MAC_SUPPRESSION)
                }
                None => false,
            };
        }
        self.standing
    }

    /// The 0.8.3 rule. `None` drops the event.
    fn rule_083(&self, loc: (f64, f64), dx: f64, dy: f64, now: Instant) -> Option<(f64, f64)> {
        if dx == 0.0 && dy == 0.0 {
            return None;
        }
        if let Some(Warp { at, from, park }) = self.last_warp {
            let (exp_dx, exp_dy) = (park.0 - from.0, park.1 - from.1);
            let fresh = now.saturating_duration_since(at) <= Duration::from_millis(60);
            let jumped = exp_dx.abs() > 4.0 || exp_dy.abs() > 4.0;
            let at_park = (loc.0 - park.0).abs() <= 4.0 && (loc.1 - park.1).abs() <= 4.0;
            let matches = (dx - exp_dx).abs() <= 4.0 && (dy - exp_dy).abs() <= 4.0;
            if fresh && jumped && at_park && matches {
                return None;
            }
        }
        Some((dx, dy))
    }
}

fn global_point(displays: &[DisplayInfo], at: (u32, f64, f64)) -> (f64, f64) {
    displays
        .iter()
        .find(|d| d.id == at.0)
        .map_or((at.1, at.2), |d| (f64::from(d.local_x) + at.1, f64::from(d.local_y) + at.2))
}

struct MockInner {
    displays: Mutex<Vec<DisplayInfo>>,
    applied_arrangements: Mutex<Vec<Vec<DisplayPosition>>>,
    fail_apply_arrangement: Mutex<Option<String>>,
    environment: Mutex<Option<seam_platform::EnvironmentSink>>,
    activity_refreshes: AtomicU64,
    #[cfg(test)]
    reject_entry: AtomicBool,
    #[cfg(test)]
    motion_delay: Mutex<Duration>,
    watch_cb: Mutex<Option<Box<dyn Fn() + Send>>>,
    sink: Mutex<Option<CaptureSink>>,
    grabbed: AtomicBool,
    started: AtomicBool,
    stopped: AtomicBool,
    fail_capture_start: AtomicBool,
    capture_start_attempts: AtomicU64,
    grab_true_calls: AtomicU64,
    heal_cursor_calls: AtomicU64,
    pointer_overlay_calls: Mutex<Vec<bool>>,
    keep_remainders_calls: Mutex<Vec<bool>>,
    permissions: Mutex<PermissionStatus>,
    cursor: Mutex<(u32, f64, f64)>,
    /// Lock order: `os` before `cursor`, never the other way round.
    os: Mutex<Option<OsPointer>>,
    injected: Mutex<Vec<InjectedEvent>>,
    /// When each entry of `injected` was recorded. Locked only while `injected` is held.
    injected_times: Mutex<Vec<Instant>>,
    injected_cv: Condvar,
    grab_cv: Condvar,
    grab_lock: Mutex<()>,
    clipboard: Arc<MockClipboard>,
    drag: Arc<seam_clipboard::MockDrag>,
    audio: MockAudioHandle,
    cue_screen: MockCueScreen,
}

/// Test controller handle paired with a [`PlatformBackend`] created via [`MockPlatform::new`].
#[derive(Clone)]
pub struct MockHandle {
    inner: Arc<MockInner>,
}

impl MockHandle {
    #[cfg(test)]
    pub(crate) fn reject_next_entry(&self) {
        self.inner.reject_entry.store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn clear_reject_entry(&self) {
        self.inner.reject_entry.store(false, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn block_input(&self, reason: seam_platform::InputBlock, blocked: bool) {
        self.inner.environment.lock().unwrap().as_ref().unwrap()(reason, blocked);
    }

    #[cfg(test)]
    pub(crate) fn activity_refreshes(&self) -> u64 {
        self.inner.activity_refreshes.load(Ordering::Relaxed)
    }

    /// Every `Inject::keep_remainders` call so far.
    #[cfg(test)]
    pub(crate) fn keep_remainders_calls(&self) -> Vec<bool> {
        self.inner.keep_remainders_calls.lock().expect("mock remainders").clone()
    }

    #[cfg(test)]
    pub(crate) fn delay_motion(&self, delay: Duration) {
        *self.inner.motion_delay.lock().unwrap() = delay;
    }

    /// Move the mock cursor the way a local device does: relative to wherever it is now.
    #[cfg(test)]
    pub(crate) fn nudge_cursor(&self, dx: f64, dy: f64) {
        let mut cur = self.inner.cursor.lock().expect("mock cursor");
        cur.1 += dx;
        cur.2 += dy;
    }

    /// Give this mock host an operating system: from now on a grab parks the cursor and
    /// [`Self::hid`] reports hardware motion the way that system does.
    pub fn set_os_pointer_model(&self, model: OsPointerModel) {
        *self.inner.os.lock().expect("mock os") = Some(OsPointer {
            model,
            started: Instant::now(),
            parked: None,
            owed_jump: (0.0, 0.0),
            held_until: None,
            filter: ParkWarpFilter::new(),
            last_warp: None,
            stale_next: false,
            parked_from: (0.0, 0.0),
            last_hand: None,
            old_stale_rule: false,
            swallowed: (0.0, 0.0),
            resting_at_park: false,
            driven_from_park: 0,
            standstill: None,
            standing: false,
            reassociated: false,
            last_hid: None,
            repair: StandstillRepair::new(),
            repair_on: true,
            repair_steps: 0,
            button_held: false,
            watch: ReturnWatch::new(),
            rows: Vec::new(),
        });
    }

    /// Tests: give the simulated macOS the assumed fault [`MacStandstill`], or take it away.
    pub fn set_mac_standstill(&self, standstill: Option<MacStandstill>) {
        if let Some(os) = self.inner.os.lock().expect("mock os").as_mut() {
            os.standstill = standstill;
            os.standing = false;
        }
    }

    /// Tests: the hand at the simulated macOS holds a mouse button from now on (or lets go).
    /// Only what the standstill repair makes of it is simulated: no button event is sent.
    pub fn set_mac_button_held(&self, held: bool) {
        if let Some(os) = self.inner.os.lock().expect("mock os").as_mut() {
            os.button_held = held;
        }
    }

    /// How often the simulated macOS backend's standstill repair did anything: associated
    /// again, carried a report or made up for standing ones.
    pub fn standstill_repair_steps(&self) -> u64 {
        self.inner.os.lock().expect("mock os").as_ref().map_or(0, |os| os.repair_steps)
    }

    /// Tests: `false` runs the simulated macOS backend without its standstill repair.
    pub fn set_standstill_repair(&self, on: bool) {
        if let Some(os) = self.inner.os.lock().expect("mock os").as_mut() {
            os.repair_on = on;
            os.repair = StandstillRepair::new();
        }
    }

    /// Tests: the simulated Windows hook recognises a sample left over from before a park as
    /// 0.8.0 to 0.8.6-beta.2 did, only within 128 units of where the cursor was. Kept to prove
    /// that the crossing bench catches what that rule let through.
    pub fn set_old_stale_sample_rule(&self, on: bool) {
        if let Some(os) = self.inner.os.lock().expect("mock os").as_mut() {
            os.old_stale_rule = on;
        }
    }

    /// One report of this host's own pointing device: the hand moved it by `(dx, dy)`.
    /// Returns `true` when nothing of it moved this host's visible cursor (the engine took the
    /// event, or the simulated system kept it). Needs [`Self::set_os_pointer_model`]; without a
    /// model the report goes to the engine as it is, located at the cursor.
    pub fn hid(&self, dx: f64, dy: f64) -> bool {
        let displays = self.inner.displays.lock().expect("mock displays").clone();
        let mut windows_move = None;
        let mut while_parked = false;
        // macOS, standstill repair: a move for the injector, in place of the report (`true`)
        // or after it.
        let mut carry = None;
        let event = {
            let mut guard = self.inner.os.lock().expect("mock os");
            let Some(os) = guard.as_mut() else {
                drop(guard);
                let at = global_point(&displays, self.cursor_pos());
                return self.emit(CapturedEvent::Move { x: at.0, y: at.1, dx, dy });
            };
            let now = Instant::now();
            let now_ms = os.now_ms(now);
            let gap = os.last_hid.replace(now).map(|last| now.saturating_duration_since(last));
            match (os.model, os.parked) {
                (OsPointerModel::MacOs { filter, .. }, Some(park)) => {
                    if os.held_until.is_some_and(|until| now < until) {
                        os.swallowed.0 += dx;
                        os.swallowed.1 += dy;
                        return true;
                    }
                    let jump = std::mem::take(&mut os.owed_jump);
                    let loc = global_point(&displays, park);
                    let hand = match filter {
                        MacFilter::Current => os
                            .filter
                            .on_grabbed_move(loc, dx + jump.0, dy + jump.1, now_ms)
                            .delta(),
                        MacFilter::Rule083 => os.rule_083(loc, dx + jump.0, dy + jump.1, now),
                    };
                    let Some((dx, dy)) = hand else {
                        return true;
                    };
                    while_parked = true;
                    CapturedEvent::Move { x: loc.0, y: loc.1, dx, dy }
                }
                (OsPointerModel::MacOs { .. }, None) => {
                    let standing = os.still_standing(now, gap);
                    let mut cur = self.inner.cursor.lock().expect("mock cursor");
                    if !standing {
                        let out = step_in_displays(&displays, cur.0, cur.1, cur.2, dx, dy);
                        if std::mem::take(&mut os.resting_at_park) {
                            os.driven_from_park += 1;
                        }
                        *cur = (out.display_id, out.x, out.y);
                    }
                    os.filter.note_hand(dx, dy, now_ms);
                    let at = global_point(&displays, *cur);
                    if os.watch.is_open() {
                        // What the backend's event tap does with a report while it holds its
                        // own cursor.
                        let rects: Vec<standstill::Rect> = displays
                            .iter()
                            .map(|d| standstill::Rect {
                                x: f64::from(d.local_x),
                                y: f64::from(d.local_y),
                                w: f64::from(d.width),
                                h: f64::from(d.height),
                            })
                            .collect();
                        if os.button_held {
                            // A drag report: the tap ends the repair and asks it nothing.
                            os.repair.on_button();
                            os.watch.on_button();
                        }
                        os.watch.on_hand_report(at, dx, dy, &rects, now_ms);
                        let step = if os.button_held {
                            Step::Pass
                        } else {
                            os.repair.on_hand_report(at, dx, dy, &rects, now_ms)
                        };
                        os.repair_steps += u64::from(step != Step::Pass);
                        match step {
                            Step::Pass => {}
                            Step::Reassociate => {
                                os.reassociated = true;
                                os.watch.note_recognition(true, true);
                            }
                            Step::Carry { dx, dy } => carry = Some((dx, dy, true)),
                            Step::CatchUp { dx, dy } => carry = Some((dx, dy, false)),
                        }
                        if os.watch.is_due(now_ms, os.repair.is_armed()) {
                            os.finish_watch(WatchEnd::Time, now);
                        }
                    }
                    CapturedEvent::Move { x: at.0, y: at.1, dx, dy }
                }
                (OsPointerModel::Windows { .. }, Some(park)) => {
                    let loc = global_point(&displays, park);
                    let hint = os
                        .last_hand
                        .replace((dx, dy, now_ms))
                        .filter(|(_, _, at)| now_ms.saturating_sub(*at) <= seam_platform::warp::HAND_HINT_MS)
                        .map_or((0.0, 0.0), |(hx, hy, _)| (hx, hy));
                    let (mut dx, mut dy) = (dx, dy);
                    if std::mem::take(&mut os.stale_next) {
                        // Windows computed this sample where the cursor was before the park.
                        let from = os.parked_from;
                        let at = (from.0 + dx, from.1 + dy);
                        let hint = (!os.old_stale_rule).then_some(hint);
                        if seam_platform::warp::sample_from_before_move(at, from, loc, hint) {
                            os.swallowed.0 += dx;
                            os.swallowed.1 += dy;
                            return true;
                        }
                        // Not recognised: the hook measures it from the park point.
                        (dx, dy) = (at.0 - loc.0, at.1 - loc.1);
                    }
                    while_parked = true;
                    CapturedEvent::Move { x: loc.0, y: loc.1, dx, dy }
                }
                (OsPointerModel::Windows { .. }, None) => {
                    os.last_hand = Some((dx, dy, now_ms));
                    let before = *self.inner.cursor.lock().expect("mock cursor");
                    let out = step_in_displays(&displays, before.0, before.1, before.2, dx, dy);
                    let proposed = (out.display_id, out.x, out.y);
                    windows_move = Some((before, proposed));
                    let at = global_point(&displays, proposed);
                    CapturedEvent::Move { x: at.0, y: at.1, dx, dy }
                }
            }
        };
        if let Some((dx, dy, true)) = carry {
            if self.emit(CapturedEvent::CarryMove { dx, dy, drag: None, from: None }) {
                // The injector moves the cursor: the report itself goes no further.
                return true;
            }
            if let Some(os) = self.inner.os.lock().expect("mock os").as_mut() {
                os.repair.end(standstill::End::Refused);
            }
        }
        let suppressed = self.emit(event);
        if let (Some((dx, dy, false)), CapturedEvent::Move { x, y, .. }) = (carry, event) {
            self.emit(CapturedEvent::CarryMove { dx, dy, drag: None, from: Some((x, y)) });
        }
        if while_parked && !suppressed {
            // The grab ended while this report was on its way through the hook: the engine
            // left it to the system, which moves the cursor from wherever it is by now.
            if let CapturedEvent::Move { dx, dy, .. } = event {
                let mut cur = self.inner.cursor.lock().expect("mock cursor");
                let out = step_in_displays(&displays, cur.0, cur.1, cur.2, dx, dy);
                *cur = (out.display_id, out.x, out.y);
            }
        }
        if let (Some((before, proposed)), false) = (windows_move, suppressed) {
            // The hook let the move through: Windows applies it now.
            let mut guard = self.inner.os.lock().expect("mock os");
            let mut cur = self.inner.cursor.lock().expect("mock cursor");
            if *cur != before {
                // Something placed the cursor meanwhile: the move applies from there.
                let out = step_in_displays(&displays, cur.0, cur.1, cur.2, dx, dy);
                *cur = (out.display_id, out.x, out.y);
            } else {
                *cur = proposed;
            }
            if let Some(os) = guard.as_mut() {
                if std::mem::take(&mut os.resting_at_park) {
                    os.driven_from_park += 1;
                }
            }
        }
        suppressed
    }

    /// Hand travel the simulated operating system never delivered since the last call.
    pub fn take_os_swallowed(&self) -> (f64, f64) {
        self.inner
            .os
            .lock()
            .expect("mock os")
            .as_mut()
            .map_or((0.0, 0.0), |os| std::mem::take(&mut os.swallowed))
    }

    /// How often the hand found the visible cursor still at the park point: the grab ended and
    /// nothing placed the cursor before the user moved it.
    pub fn driven_from_park(&self) -> u64 {
        self.inner
            .os
            .lock()
            .expect("mock os")
            .as_ref()
            .map_or(0, |os| os.driven_from_park)
    }

    /// `true` while the simulated system hides this host's cursor at its park point.
    pub fn cursor_parked(&self) -> bool {
        self.inner
            .os
            .lock()
            .expect("mock os")
            .as_ref()
            .is_some_and(|os| os.parked.is_some())
    }

    /// Simulate a local captured input event on the mock capture hook thread.
    /// Returns `true` if the engine suppressed the event locally.
    pub fn emit(&self, event: CapturedEvent) -> bool {
        let mut guard = self.inner.sink.lock().expect("mock sink lock");
        match guard.as_mut() {
            Some(sink) => sink(event),
            None => false,
        }
    }

    /// Returns `true` if `Capture::set_grab(true)` is currently active.
    pub fn is_grabbed(&self) -> bool {
        self.inner.grabbed.load(Ordering::Acquire)
    }

    /// Wait until `is_grabbed() == expected` or `timeout` elapses.
    pub fn wait_for_grab(&self, expected: bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.grab_lock.lock().expect("mock grab lock");
        while self.inner.grabbed.load(Ordering::Acquire) != expected {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (g, res) = self
                .inner
                .grab_cv
                .wait_timeout(guard, rem)
                .expect("grab_cv wait");
            guard = g;
            if res.timed_out() && self.inner.grabbed.load(Ordering::Acquire) != expected {
                return false;
            }
        }
        true
    }

    /// Returns `true` if `Capture::start` was called.
    pub fn is_started(&self) -> bool {
        self.inner.started.load(Ordering::Acquire)
    }

    /// Returns `true` if `Capture::stop` was called.
    pub fn is_stopped(&self) -> bool {
        self.inner.stopped.load(Ordering::Acquire)
    }

    /// Control whether future `Capture::start` calls fail or succeed.
    pub fn set_fail_capture_start(&self, fail: bool) {
        self.inner.fail_capture_start.store(fail, Ordering::Release);
    }

    /// Simulate an unexpected platform capture stop/degradation (`Capture::is_active()` returning
    /// `false`) without invoking `Capture::stop()` directly (for objective safety-net tests).
    pub fn set_capture_active_simulated(&self, active: bool) {
        self.inner.started.store(active, Ordering::Release);
    }

    /// Update the simulated OS permission status returned by `permissions()`.
    pub fn set_permissions(&self, accessibility: bool, input_monitoring: bool) {
        let mut perms = self.inner.permissions.lock().expect("mock permissions");
        perms.accessibility = accessibility;
        perms.input_monitoring = input_monitoring;
    }

    /// Number of times `Capture::start` was attempted.
    pub fn capture_start_attempts(&self) -> u64 {
        self.inner.capture_start_attempts.load(Ordering::Acquire)
    }

    /// Number of times `Capture::set_grab(true)` was invoked by the engine.
    pub fn grab_true_calls(&self) -> u64 {
        self.inner.grab_true_calls.load(Ordering::Acquire)
    }

    /// Number of times `heal_cursor` was invoked by the engine.
    pub fn heal_cursor_calls(&self) -> u64 {
        self.inner.heal_cursor_calls.load(Ordering::Acquire)
    }

    /// Every value the engine passed to `Inject::set_pointer_overlay_armed`, in order.
    pub fn pointer_overlay_calls(&self) -> Vec<bool> {
        self.inner
            .pointer_overlay_calls
            .lock()
            .expect("mock pointer overlay")
            .clone()
    }

    /// `true` while the engine has the pointer overlay armed on this mock host.
    pub fn pointer_overlay_armed(&self) -> bool {
        self.pointer_overlay_calls().last().copied().unwrap_or(false)
    }

    /// Replace the mock host's attached displays and invoke the registered watcher callback.
    pub fn set_displays(&self, displays: Vec<DisplayInfo>) {
        *self.inner.displays.lock().expect("mock displays") = displays;
        if let Some(cb) = self.inner.watch_cb.lock().expect("mock watch_cb").as_ref() {
            cb();
        }
    }

    /// Return all `apply_arrangement` calls received by this mock host so far.
    pub fn applied_arrangements(&self) -> Vec<Vec<DisplayPosition>> {
        self.inner
            .applied_arrangements
            .lock()
            .expect("mock applied_arrangements")
            .clone()
    }

    /// Configure whether future `Displays::apply_arrangement` calls should fail with `err`.
    pub fn set_fail_apply_arrangement(&self, err: Option<String>) {
        *self
            .inner
            .fail_apply_arrangement
            .lock()
            .expect("mock fail_apply_arrangement") = err;
    }

    /// Return current displays of this mock host.
    pub fn displays(&self) -> Vec<DisplayInfo> {
        self.inner.displays.lock().expect("mock displays").clone()
    }

    /// Snapshot of all events injected into this mock host so far.
    pub fn injected(&self) -> Vec<InjectedEvent> {
        self.inner.injected.lock().expect("mock injected").clone()
    }

    /// The events injected from index `from` on, each with the moment it was recorded.
    pub fn injected_since(&self, from: usize) -> Vec<(Instant, InjectedEvent)> {
        let guard = self.inner.injected.lock().expect("mock injected");
        let times = self.inner.injected_times.lock().expect("mock injected times");
        times.iter().copied().zip(guard.iter().cloned()).skip(from).collect()
    }

    /// Capacity of the mock sink's event log, for correlating growth with cold captures.
    #[cfg(feature = "input-bench")]
    pub fn injected_capacity(&self) -> usize {
        self.inner.injected.lock().expect("mock injected").capacity()
    }

    /// Clear the recorded injected event log.
    pub fn clear_injected(&self) {
        let mut guard = self.inner.injected.lock().expect("mock injected");
        guard.clear();
        self.inner.injected_times.lock().expect("mock injected times").clear();
    }

    /// Block until `pred(&injected_events)` returns `true` or `timeout` elapses.
    pub fn wait_for_injected<F>(&self, timeout: Duration, mut pred: F) -> bool
    where
        F: FnMut(&[InjectedEvent]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.injected.lock().expect("mock injected");
        while !pred(&guard) {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (g, res) = self
                .inner
                .injected_cv
                .wait_timeout(guard, rem)
                .expect("injected_cv wait");
            guard = g;
            if res.timed_out() && !pred(&guard) {
                return false;
            }
        }
        true
    }

    /// A report with no park displacement, suppression interval or stale location.
    #[cfg(test)]
    pub(crate) fn ideal_hand(&self, dx: f64, dy: f64) -> bool {
        let (x, y) = {
            let displays = self.inner.displays.lock().expect("mock displays");
            let mut cur = self.inner.cursor.lock().expect("mock cursor");
            if !self.is_grabbed() {
                let out = step_in_displays(&displays, cur.0, cur.1, cur.2, dx, dy);
                *cur = (out.display_id, out.x, out.y);
            }
            global_point(&displays, *cur)
        };
        self.emit(CapturedEvent::Move { x, y, dx, dy })
    }

    /// Current cursor position `(display_id, local_x, local_y)` tracked by `MockInject`.
    pub fn cursor_pos(&self) -> (u32, f64, f64) {
        *self.inner.cursor.lock().expect("mock cursor")
    }

    /// Directly set the mock cursor position `(display_id, local_x, local_y)` for test setup.
    pub fn set_cursor_pos(&self, display_id: u32, x: f64, y: f64) {
        if let Some(os) = self.inner.os.lock().expect("mock os").as_mut() {
            os.resting_at_park = false;
        }
        *self.inner.cursor.lock().expect("mock cursor") = (display_id, x, y);
    }

    /// Access the in-memory [`MockClipboard`] bound to this mock host (never touches OS clipboard).
    pub fn clipboard(&self) -> Arc<MockClipboard> {
        Arc::clone(&self.inner.clipboard)
    }

    /// The made-up drag of this mock host (never looks at a real drag).
    pub fn drag(&self) -> Arc<seam_clipboard::MockDrag> {
        Arc::clone(&self.inner.drag)
    }

    /// Access the in-memory [`MockAudioHandle`] bound to this mock host (never touches OS audio).
    pub fn audio(&self) -> MockAudioHandle {
        self.inner.audio.clone()
    }

    /// The screen that writes down the focus cues of this mock host (never draws).
    pub fn cue_screen(&self) -> MockCueScreen {
        self.inner.cue_screen.clone()
    }
}

struct MockDisplays {
    inner: Arc<MockInner>,
}

impl Displays for MockDisplays {
    fn cue_surface(&self) -> Option<Box<dyn seam_platform::CueSurface>> {
        self.inner.cue_screen.surface()
    }

    fn list(&self) -> Vec<DisplayInfo> {
        self.inner.displays.lock().expect("mock displays").clone()
    }

    fn watch(&self, cb: Box<dyn Fn() + Send>) {
        *self.inner.watch_cb.lock().expect("mock watch_cb") = Some(cb);
    }

    fn apply_arrangement(&self, positions: &[DisplayPosition]) -> Result<()> {
        self.inner
            .applied_arrangements
            .lock()
            .expect("mock applied_arrangements")
            .push(positions.to_vec());

        if let Some(err) = self
            .inner
            .fail_apply_arrangement
            .lock()
            .expect("mock fail_apply_arrangement")
            .clone()
        {
            return Err(anyhow!(err));
        }

        let mut displays = self.inner.displays.lock().expect("mock displays");
        if displays.is_empty() || positions.is_empty() {
            return Ok(());
        }
        for pos in positions {
            if !displays.iter().any(|d| d.id == pos.display_id) {
                return Err(anyhow!("unknown mock display id {}", pos.display_id));
            }
        }
        let primary_id = displays
            .iter()
            .find(|d| d.primary)
            .unwrap_or(&displays[0])
            .id;
        let (px, py) = positions
            .iter()
            .find(|p| p.display_id == primary_id)
            .map(|p| (p.local_x, p.local_y))
            .unwrap_or((0, 0));
        for d in displays.iter_mut() {
            if let Some(pos) = positions.iter().find(|p| p.display_id == d.id) {
                d.local_x = pos.local_x.saturating_sub(px);
                d.local_y = pos.local_y.saturating_sub(py);
            }
        }
        Ok(())
    }
}

struct MockCapture {
    inner: Arc<MockInner>,
}

impl Capture for MockCapture {
    fn note_activity(&self) {
        self.inner.activity_refreshes.fetch_add(1, Ordering::Relaxed);
    }

    fn watch_environment(&mut self, sink: seam_platform::EnvironmentSink) {
        *self.inner.environment.lock().unwrap() = Some(sink);
    }

    fn start(&mut self, sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>) -> Result<()> {
        self.inner
            .capture_start_attempts
            .fetch_add(1, Ordering::AcqRel);
        if self.inner.fail_capture_start.load(Ordering::Acquire) {
            self.inner.started.store(false, Ordering::Release);
            *self.inner.sink.lock().expect("mock sink") = None;
            return Err(anyhow!("mock capture start failed"));
        }
        *self.inner.sink.lock().expect("mock sink") = Some(sink);
        self.inner.stopped.store(false, Ordering::Release);
        self.inner.started.store(true, Ordering::Release);
        Ok(())
    }

    fn set_grab(&self, grab: bool) {
        if grab {
            self.inner.grab_true_calls.fetch_add(1, Ordering::AcqRel);
            if !self.is_active() {
                return;
            }
        }
        {
            // What the platform backend does to the real cursor on a grab and on a release.
            let displays = self.inner.displays.lock().expect("mock displays").clone();
            let mut os = self.inner.os.lock().expect("mock os");
            if let Some(os) = os.as_mut() {
                if grab {
                    let mut cur = self.inner.cursor.lock().expect("mock cursor");
                    os.park(&displays, &mut cur, Instant::now());
                } else {
                    os.release(Instant::now());
                }
            }
        }
        let _guard = self.inner.grab_lock.lock().expect("mock grab lock");
        self.inner.grabbed.store(grab, Ordering::Release);
        self.inner.grab_cv.notify_all();
    }

    fn take_cursor_return_rows(&self) -> Vec<ReturnRow> {
        self.inner
            .os
            .lock()
            .expect("mock os")
            .as_mut()
            .map_or_else(Vec::new, |os| std::mem::take(&mut os.rows))
    }

    fn stop(&mut self) {
        self.set_grab(false);
        self.inner.started.store(false, Ordering::Release);
        self.inner.stopped.store(true, Ordering::Release);
        *self.inner.sink.lock().expect("mock sink") = None;
    }

    fn is_active(&self) -> bool {
        self.inner.started.load(Ordering::Acquire) && !self.inner.stopped.load(Ordering::Acquire)
    }
}

struct MockInject {
    inner: Arc<MockInner>,
}

impl MockInject {
    /// An absolute placement: the cursor no longer rests where the park left it. Relative
    /// motion applied to a cursor that still rests there means the user is driving a cursor
    /// that reappeared at the park point.
    /// Move the cursor as the injector does. The simulated system is held meanwhile: the event
    /// tap sees the injector's own pointer event go by, located where it put the cursor, before
    /// any report of the hand that is located there (an assumption about the real event stream).
    fn move_cursor<T>(&self, placed: bool, apply: impl FnOnce(&[DisplayInfo], &mut (u32, f64, f64)) -> T) -> T {
        let displays = self.inner.displays.lock().expect("mock displays").clone();
        let mut os = self.inner.os.lock().expect("mock os");
        let mut cur = self.inner.cursor.lock().expect("mock cursor");
        let out = apply(&displays, &mut cur);
        if let Some(os) = os.as_mut() {
            if std::mem::take(&mut os.resting_at_park) && !placed {
                os.driven_from_park += 1;
            }
            let at = global_point(&displays, *cur);
            os.repair.on_own_move(at);
            let now_ms = os.now_ms(Instant::now());
            os.watch.on_own_move(at, now_ms);
        }
        out
    }

    fn record(&self, ev: InjectedEvent) {
        let mut guard = self.inner.injected.lock().expect("mock injected");
        guard.push(ev);
        self.inner.injected_times.lock().expect("mock injected times").push(Instant::now());
        self.inner.injected_cv.notify_all();
    }
}

/// Step `(dx, dy)` inside a host's display union, transitioning seamlessly across internal shared
/// edges and reporting [`BlockedEdge`] ONLY when blocked by an outer edge of the display union.
fn step_in_displays(
    displays: &[DisplayInfo],
    cur_display_id: u32,
    cur_x: f64,
    cur_y: f64,
    dx: f64,
    dy: f64,
) -> MoveOutcome {
    let valid: Vec<&DisplayInfo> = displays
        .iter()
        .filter(|d| d.width > 0 && d.height > 0)
        .collect();
    if valid.is_empty() {
        return MoveOutcome {
            display_id: cur_display_id,
            x: cur_x + dx,
            y: cur_y + dy,
            blocked: None,
        };
    }

    let mut disp = valid
        .iter()
        .copied()
        .find(|d| d.id == cur_display_id)
        .or_else(|| valid.iter().copied().find(|d| d.primary))
        .unwrap_or(valid[0]);

    let mut x = cur_x.clamp(0.0, (f64::from(disp.width) - 1.0).max(0.0));
    let mut y = cur_y.clamp(0.0, (f64::from(disp.height) - 1.0).max(0.0));
    let mut rem_dx = if dx.is_finite() { dx } else { 0.0 };
    let mut rem_dy = if dy.is_finite() { dy } else { 0.0 };
    let mut blocked: Option<BlockedEdge> = None;

    let max_iters = valid.len().max(1) + 4;
    for _ in 0..max_iters {
        let max_x = (f64::from(disp.width) - 1.0).max(0.0);
        let max_y = (f64::from(disp.height) - 1.0).max(0.0);

        let nx = x + rem_dx;
        let ny = y + rem_dy;

        let hit_left = rem_dx < 0.0 && nx < 0.0;
        let hit_right = rem_dx > 0.0 && nx > max_x;
        let hit_top = rem_dy < 0.0 && ny < 0.0;
        let hit_bottom = rem_dy > 0.0 && ny > max_y;

        if !hit_left && !hit_right && !hit_top && !hit_bottom {
            x = nx.clamp(0.0, max_x);
            y = ny.clamp(0.0, max_y);
            break;
        }

        let mut hits: Vec<(f64, BlockedEdge)> = Vec::with_capacity(2);
        if hit_left {
            let t = (x / -rem_dx).clamp(0.0, 1.0);
            hits.push((t, BlockedEdge::Left));
        } else if hit_right {
            let t = ((f64::from(disp.width) - x) / rem_dx).clamp(0.0, 1.0);
            hits.push((t, BlockedEdge::Right));
        }
        if hit_top {
            let t = (y / -rem_dy).clamp(0.0, 1.0);
            hits.push((t, BlockedEdge::Top));
        } else if hit_bottom {
            let t = ((f64::from(disp.height) - y) / rem_dy).clamp(0.0, 1.0);
            hits.push((t, BlockedEdge::Bottom));
        }
        hits.sort_by(|a, b| a.0.total_cmp(&b.0));

        let (t, dir) = hits[0];
        let cross_x = (x + t * rem_dx).clamp(0.0, f64::from(disp.width));
        let cross_y = (y + t * rem_dy).clamp(0.0, f64::from(disp.height));
        let g_coord = match dir {
            BlockedEdge::Left | BlockedEdge::Right => f64::from(disp.local_y) + cross_y,
            BlockedEdge::Top | BlockedEdge::Bottom => f64::from(disp.local_x) + cross_x,
        };

        // Check for a same-host neighbor display sharing this edge (NOT blocked!).
        if let Some((next_disp, seg_min, seg_max)) =
            find_same_host_neighbor_display(&valid, disp, dir, g_coord)
        {
            let next_max_x = (f64::from(next_disp.width) - 1.0).max(0.0);
            let next_max_y = (f64::from(next_disp.height) - 1.0).max(0.0);
            let clamped_g = g_coord.clamp(seg_min, seg_max);
            match dir {
                BlockedEdge::Right => {
                    rem_dx = (x + rem_dx - f64::from(disp.width)).max(0.0);
                    rem_dy *= 1.0 - t;
                    disp = next_disp;
                    x = 0.0;
                    y = (clamped_g - f64::from(disp.local_y)).clamp(0.0, next_max_y);
                }
                BlockedEdge::Left => {
                    rem_dx = (x + rem_dx + 1.0).min(0.0);
                    rem_dy *= 1.0 - t;
                    disp = next_disp;
                    x = next_max_x;
                    y = (clamped_g - f64::from(disp.local_y)).clamp(0.0, next_max_y);
                }
                BlockedEdge::Bottom => {
                    rem_dx *= 1.0 - t;
                    rem_dy = (y + rem_dy - f64::from(disp.height)).max(0.0);
                    disp = next_disp;
                    x = (clamped_g - f64::from(disp.local_x)).clamp(0.0, next_max_x);
                    y = 0.0;
                }
                BlockedEdge::Top => {
                    rem_dx *= 1.0 - t;
                    rem_dy = (y + rem_dy + 1.0).min(0.0);
                    disp = next_disp;
                    x = (clamped_g - f64::from(disp.local_x)).clamp(0.0, next_max_x);
                    y = next_max_y;
                }
            }
            continue;
        }

        // Outer edge of display union: clamp blocked axis, record `blocked`, slide on free axis.
        if blocked.is_none() {
            blocked = Some(dir);
        }
        match dir {
            BlockedEdge::Left => {
                x = 0.0;
                rem_dx = 0.0;
            }
            BlockedEdge::Right => {
                x = max_x;
                rem_dx = 0.0;
            }
            BlockedEdge::Top => {
                y = 0.0;
                rem_dy = 0.0;
            }
            BlockedEdge::Bottom => {
                y = max_y;
                rem_dy = 0.0;
            }
        }
    }

    MoveOutcome {
        display_id: disp.id,
        x,
        y,
        blocked,
    }
}

fn find_same_host_neighbor_display<'a>(
    displays: &[&'a DisplayInfo],
    src: &DisplayInfo,
    dir: BlockedEdge,
    g_coord: f64,
) -> Option<(&'a DisplayInfo, f64, f64)> {
    let src_l = i64::from(src.local_x);
    let src_r = src_l + i64::from(src.width);
    let src_t = i64::from(src.local_y);
    let src_b = src_t + i64::from(src.height);

    for &dst in displays {
        if dst.id == src.id {
            continue;
        }
        let dst_l = i64::from(dst.local_x);
        let dst_r = dst_l + i64::from(dst.width);
        let dst_t = i64::from(dst.local_y);
        let dst_b = dst_t + i64::from(dst.height);

        let (touching, seg_min, seg_max) = match dir {
            BlockedEdge::Right => (dst_l == src_r, src_t.max(dst_t), src_b.min(dst_b)),
            BlockedEdge::Left => (dst_r == src_l, src_t.max(dst_t), src_b.min(dst_b)),
            BlockedEdge::Bottom => (dst_t == src_b, src_l.max(dst_l), src_r.min(dst_r)),
            BlockedEdge::Top => (dst_b == src_t, src_l.max(dst_l), src_r.min(dst_r)),
        };

        if touching && seg_max > seg_min {
            let min_f = seg_min as f64;
            let max_f = seg_max as f64;
            if g_coord >= min_f && g_coord <= max_f {
                return Some((dst, min_f, max_f));
            }
        }
    }
    None
}

impl Inject for MockInject {
    fn keep_remainders(&self, on: bool) {
        self.inner.keep_remainders_calls.lock().expect("mock remainders").push(on);
    }

    fn set_pointer_overlay_armed(&self, armed: bool) {
        self.inner
            .pointer_overlay_calls
            .lock()
            .expect("mock pointer overlay")
            .push(armed);
    }

    fn move_rel(&self, dx: f64, dy: f64) {
        let _ = self.move_rel_checked(dx, dy);
    }

    fn move_rel_checked(&self, dx: f64, dy: f64) -> MoveOutcome {
        #[cfg(test)]
        {
            let delay = std::mem::take(&mut *self.inner.motion_delay.lock().unwrap());
            if !delay.is_zero() { std::thread::sleep(delay); }
        }
        #[cfg(feature = "input-bench")]
        input_trace::mark(Stage::Inject, dx as u64);
        let outcome = self.move_cursor(false, |displays, cur| {
            let out = step_in_displays(displays, cur.0, cur.1, cur.2, dx, dy);
            *cur = (out.display_id, out.x, out.y);
            out
        });
        self.record(InjectedEvent::MoveRel { dx, dy });
        outcome
    }

    fn carry_local_move(&self, dx: f64, dy: f64, _drag: Option<Button>, from: Option<(f64, f64)>) -> MoveOutcome {
        let outcome = self.move_cursor(false, |displays, cur| {
            if let Some(at) = from.and_then(|(gx, gy)| {
                displays
                    .iter()
                    .find(|d| {
                        let (x, y) = (gx - f64::from(d.local_x), gy - f64::from(d.local_y));
                        x >= 0.0 && y >= 0.0 && x < f64::from(d.width) && y < f64::from(d.height)
                    })
                    .map(|d| (d.id, gx - f64::from(d.local_x), gy - f64::from(d.local_y)))
            }) {
                *cur = at;
            }
            let out = step_in_displays(displays, cur.0, cur.1, cur.2, dx, dy);
            *cur = (out.display_id, out.x, out.y);
            out
        });
        self.record(InjectedEvent::MoveRel { dx, dy });
        outcome
    }

    #[cfg(test)]
    fn place_entry(&self, display_id: u32, x: f64, y: f64) -> bool {
        if self.inner.reject_entry.swap(false, Ordering::AcqRel) { return false; }
        self.move_abs(display_id, x, y);
        true
    }

    fn move_abs(&self, display_id: u32, x: f64, y: f64) {
        self.move_cursor(true, |_, cur| *cur = (display_id, x, y));
        self.record(InjectedEvent::MoveAbs { display_id, x, y });
    }

    fn button(&self, b: Button, down: bool) {
        #[cfg(feature = "input-bench")]
        input_trace::mark(Stage::Inject, 0);
        self.record(InjectedEvent::Button { button: b, down });
    }

    fn wheel(&self, dx: f64, dy: f64, precise: bool) {
        self.record(InjectedEvent::Wheel { dx, dy, precise });
    }

    fn scroll(&self, ev: ScrollEvent) {
        #[cfg(feature = "input-bench")]
        input_trace::mark(Stage::Inject, 0);
        self.record(InjectedEvent::Scroll(ev));
    }

    fn key(&self, usage: u16, down: bool) {
        #[cfg(feature = "input-bench")]
        input_trace::mark(Stage::Inject, 0);
        self.record(InjectedEvent::Key { usage, down });
    }

    fn key_repeat(&self, usage: u16) {
        self.record(InjectedEvent::KeyRepeat { usage });
    }

    fn lock_screen(&self) {
        self.record(InjectedEvent::LockScreen);
    }

    fn cursor_pos(&self) -> (u32, f64, f64) {
        *self.inner.cursor.lock().expect("mock cursor")
    }
}

/// Factory for constructing a controllable in-memory [`PlatformBackend`] for headless testing.
pub struct MockPlatform;

impl MockPlatform {
    /// Create a mock backend reporting the host's native OS and given `displays`.
    #[allow(clippy::new_ret_no_self)]
    pub fn new(displays: Vec<DisplayInfo>) -> (MockHandle, PlatformBackend) {
        Self::with_os(crate::config::current_os(), displays)
    }

    /// Create a mock backend reporting a specific `os` (useful for cross-OS modifier tests).
    pub fn with_os(os: Os, displays: Vec<DisplayInfo>) -> (MockHandle, PlatformBackend) {
        Self::with_os_and_downloads(os, displays, None)
    }

    /// A mock computer of a platform the wire cannot name (Linux): it says `platform.wire_os()`
    /// in its messages and announces the rest with the platform beacon, as the real one does.
    pub fn with_platform(
        platform: seam_proto::Platform,
        displays: Vec<DisplayInfo>,
    ) -> (MockHandle, PlatformBackend) {
        let (handle, mut backend) = Self::with_os(platform.wire_os(), displays);
        backend.platform = platform;
        (handle, backend)
    }

    /// Create a mock backend reporting a specific `os` and an explicit temporary `downloads_dir`
    /// for clipboard file-transfer tests (so tests never touch the user's real Downloads folder).
    pub fn with_os_and_downloads(
        os: Os,
        displays: Vec<DisplayInfo>,
        downloads_dir: Option<PathBuf>,
    ) -> (MockHandle, PlatformBackend) {
        Self::with_permissions_and_capture(
            os,
            displays,
            downloads_dir,
            PermissionStatus {
                accessibility: true,
                input_monitoring: true,
                elevated: false,
                note: None,
            },
            false,
        )
    }

    /// Create a mock backend with controllable initial `permissions` and `fail_capture_start`
    /// behavior (used to test missing-permission, capture-failure, and auto-recovery paths).
    pub fn with_permissions_and_capture(
        os: Os,
        displays: Vec<DisplayInfo>,
        downloads_dir: Option<PathBuf>,
        initial_permissions: PermissionStatus,
        fail_capture_start: bool,
    ) -> (MockHandle, PlatformBackend) {
        let primary_id = displays
            .iter()
            .find(|d| d.primary)
            .or_else(|| displays.first())
            .map(|d| d.id)
            .unwrap_or(1);

        let clipboard = Arc::new(MockClipboard::new());
        let drag = Arc::new(seam_clipboard::MockDrag::default());
        let (audio_handle, audio_backend) = MockAudioBackend::with_handle();
        let inner = Arc::new(MockInner {
            displays: Mutex::new(displays),
            applied_arrangements: Mutex::new(Vec::new()),
            fail_apply_arrangement: Mutex::new(None),
            environment: Mutex::new(None),
            activity_refreshes: AtomicU64::new(0),
            #[cfg(test)]
            reject_entry: AtomicBool::new(false),
            #[cfg(test)]
            motion_delay: Mutex::new(Duration::ZERO),
            watch_cb: Mutex::new(None),
            sink: Mutex::new(None),
            grabbed: AtomicBool::new(false),
            started: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            fail_capture_start: AtomicBool::new(fail_capture_start),
            capture_start_attempts: AtomicU64::new(0),
            grab_true_calls: AtomicU64::new(0),
            heal_cursor_calls: AtomicU64::new(0),
            pointer_overlay_calls: Mutex::new(Vec::new()),
            keep_remainders_calls: Mutex::new(Vec::new()),
            permissions: Mutex::new(initial_permissions),
            cursor: Mutex::new((primary_id, 100.0, 100.0)),
            os: Mutex::new(None),
            injected: Mutex::new(Vec::new()),
            injected_times: Mutex::new(Vec::new()),
            injected_cv: Condvar::new(),
            grab_cv: Condvar::new(),
            grab_lock: Mutex::new(()),
            clipboard: Arc::clone(&clipboard),
            drag: Arc::clone(&drag),
            audio: audio_handle,
            cue_screen: MockCueScreen::default(),
        });

        let handle = MockHandle {
            inner: Arc::clone(&inner),
        };
        let perms_inner = Arc::clone(&inner);
        let heal_inner = Arc::clone(&inner);
        let backend = PlatformBackend {
            displays: Box::new(MockDisplays {
                inner: Arc::clone(&inner),
            }),
            capture: Box::new(MockCapture {
                inner: Arc::clone(&inner),
            }),
            inject: Box::new(MockInject { inner }),
            os,
            platform: seam_proto::Platform::from_wire(os),
            permissions: Arc::new(move || {
                perms_inner.permissions.lock().expect("mock permissions").clone()
            }),
            request_permissions: Arc::new(|| {}),
            request_permission: Arc::new(|_| {}),
            heal_cursor: Arc::new(move || {
                heal_inner.heal_cursor_calls.fetch_add(1, Ordering::AcqRel);
            }),
            clipboard,
            clipboard_downloads_dir: downloads_dir,
            audio: audio_backend,
            drag,
        };

        (handle, backend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disp(id: u32, lx: i32, ly: i32, w: u32, h: u32, primary: bool) -> DisplayInfo {
        DisplayInfo {
            id,
            name: format!("D{id}"),
            local_x: lx,
            local_y: ly,
            width: w,
            height: h,
            scale: 1.0,
            primary,
        }
    }

    #[test]
    fn mock_move_rel_checked_distinguishes_internal_seams_from_outer_edges() {
        let displays = vec![
            disp(1, 0, 0, 1920, 1080, true),
            disp(2, 1920, 0, 1920, 1080, false),
        ];

        // Crossing internal seam 1 -> 2 is NOT blocked!
        let out = step_in_displays(&displays, 1, 1915.0, 500.0, 20.0, 0.0);
        assert_eq!(out.display_id, 2);
        assert!((out.x - 15.0).abs() < 1e-6);
        assert!((out.y - 500.0).abs() < 1e-6);
        assert_eq!(out.blocked, None);

        // Hitting outer right edge of display 2 IS blocked!
        let out2 = step_in_displays(&displays, 2, 1915.0, 500.0, 20.0, 10.0);
        assert_eq!(out2.display_id, 2);
        assert!((out2.x - 1919.0).abs() < 1e-6);
        assert!((out2.y - 510.0).abs() < 1e-6);
        assert_eq!(out2.blocked, Some(BlockedEdge::Right));

        // Hitting outer left edge of display 1 IS blocked!
        let out3 = step_in_displays(&displays, 1, 0.0, 500.0, -5.0, 0.0);
        assert_eq!(out3.display_id, 1);
        assert!((out3.x - 0.0).abs() < 1e-6);
        assert_eq!(out3.blocked, Some(BlockedEdge::Left));
    }
}

/// Deterministic version comparison. The device still reports every millisecond. Only the
/// location is pinned during suppression. If dissociation alone pins it, neither version
/// would drift, and none of the differences below would follow on a real Mac.
#[cfg(test)]
mod input_gauges_driving {
    use super::*;
    use seam_platform::warp::GrabbedMove;

    #[derive(Debug, Default)]
    struct Drive {
        reparks: usize,
        corrected: usize,
        wrong: usize,
        lost: f64,
        added: f64,
        pushes: usize,
        peak_owed: f64,
    }

    impl OsPointer {
        // Horizontal stroke from the left edge, seen at the tap before the engine's
        // separate reverse-lunge guard. Count a push only on crossing the seam against
        // the reference hand. Continue the grab after a push to compare the same reports.
        fn drive(&mut self, interval: Duration, hand: &[f64]) -> Drive {
            let display = DisplayInfo {
                id: 1, name: String::new(), local_x: 0, local_y: 0,
                width: 2560, height: 1440, scale: 1.0, primary: true,
            };
            let mut cursor = (1, 0.0, 720.0);
            self.park(&[display], &mut cursor, self.started);
            let mut stats = Drive::default();
            let mut reference = -16.0;
            let mut applied = reference;
            for (index, &dx) in hand.iter().enumerate() {
                let now = self.started + Duration::from_millis(index as u64 + 1);
                let warp = self.last_warp.unwrap();
                let age = now.duration_since(warp.at);
                if age >= interval {
                    cursor.1 = (cursor.1 + dx).clamp(0.0, 2559.0);
                }
                let loc = (cursor.1, cursor.2);
                let jump = std::mem::take(&mut self.owed_jump);
                let ms = self.now_ms(now);
                let verdict = self.filter.on_grabbed_move(loc, dx + jump.0, jump.1, ms);
                let sent = verdict.delta().unwrap_or_default().0;
                stats.corrected += usize::from(matches!(verdict, GrabbedMove::Corrected { .. }));
                stats.wrong += usize::from(sent != dx);
                // Error projected along this report's intended direction.
                let error = (sent - dx) * dx.signum();
                stats.lost += (-error).max(0.0);
                stats.added += error.max(0.0);
                reference += dx;
                let before = applied;
                applied += sent;
                stats.pushes += usize::from(before < 0.0 && applied >= 0.0 && reference < 0.0);

                // The tap checks drift only after a forwarded report, outside its 150 ms
                // settle window. A re-park does NOT begin a new grab or clear pending debt.
                if verdict.delta().is_some() && age >= Duration::from_millis(150)
                    && (loc.0 - warp.park.0).abs() > 8.0
                {
                    stats.reparks += 1;
                    if matches!(self.model, OsPointerModel::MacOs { warp: MacWarp::JumpInNextEvent, .. }) {
                        self.owed_jump.0 += warp.park.0 - loc.0;
                    }
                    self.filter.note_warp(Some(loc), warp.park, ms);
                    self.last_warp = Some(Warp { at: now, from: loc, park: warp.park });
                    cursor.1 = warp.park.0;
                }
                if let Some((owed, _)) = self.filter.pending_jump() {
                    stats.peak_owed = stats.peak_owed.max(owed.abs());
                }
            }
            stats
        }
    }

    fn compare(warp: MacWarp, hand: &[f64]) -> [Drive; 2] {
        [MAC_SUPPRESSION, Duration::ZERO].map(|interval| {
            let (mock, _backend) = MockPlatform::new(Vec::new());
            mock.set_os_pointer_model(OsPointerModel::MacOs { warp, filter: MacFilter::Current });
            let mut guard = mock.inner.os.lock().unwrap();
            let stats = guard.as_mut().unwrap().drive(interval, hand);
            println!("{warp:?} first={} {interval:?} {stats:?}", hand[0]);
            stats
        })
    }

    #[test]
    fn sharp_change_after_a_small_repark_without_a_jump() {
        // A hand that trembles about the park, then slows sharply after leaving it.
        let mut hand: Vec<f64> = (0..149).map(|i| if i % 2 == 0 { -1.0 } else { 1.0 }).collect();
        hand.extend([-9.0, -2.0]);
        let [default, zero] = compare(MacWarp::NoJump, &hand);
        assert_eq!((default.reparks, default.wrong, default.added), (0, 0, 0.0));
        assert_eq!((zero.reparks, zero.wrong, zero.added), (1, 1, 10.0));
    }

    #[test]
    fn same_hand_under_default_and_zero_suppression() {
        for warp in [MacWarp::NoJump, MacWarp::JumpInNextEvent] {
            let [default, zero] = compare(warp, &[-1.0; 1000]);
            assert_eq!((default.reparks, zero.reparks), (3, 6));
            assert_eq!((default.wrong, zero.wrong), (0, 0));
            assert_eq!(zero.corrected, if warp == MacWarp::NoJump { 0 } else { 7 });

            let [default, zero] = compare(warp, &[-9.0; 1000]);
            assert_eq!((default.reparks, zero.reparks), (4, 6));

            assert_eq!(zero.peak_owed, 7.0 * 1280.0);
            if warp == MacWarp::JumpInNextEvent {
                // At 250, 500 and 750 ms the warp exactly cancels the next
                // report (-9 + 9). The filter drops a zero before it can split it.
                assert_eq!((default.wrong, default.lost, default.pushes), (3, 27.0, 0));
                // The simulated grab continues after each push, so a stroke can
                // cross back again after the next 150 reports.
                assert_eq!((zero.wrong, zero.pushes), (7, 7));
                assert_eq!(zero.lost, zero.peak_owed);
            } else {
                assert_eq!((default.wrong, zero.wrong, zero.pushes), (0, 0, 0));
            }
        }
    }
}
