//! Focus cue: the engine's side. It notices that the cursor arrived here, or that one of this
//! keyboard's hotkeys could not do its work, and hands that to its own thread, `seam-focus-cue`.
//! What is shown, where and for how long is decided in `seam_core::cue`; the window is the
//! platform's ([`CueSurface`]).
//!
//! The input threads never wait for any of it. With the option off they do one atomic load per
//! focus change. With it on they compare two flags under the `hot` lock, as the other followers
//! of the focus do, and put a note into an unbounded queue. Nothing is drawn, allocated on a
//! screen or looked up on an input thread, no lock is shared with the drawing, and a thread that
//! hangs, fails or dies only means that no cue is shown.

use std::sync::atomic::AtomicU8;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Weak;

use seam_core::cue::{
    arrival_place, refusal_text, stay_text, CueEvent, CueHostState, CueIcon, CuePicture, CuePlace, CueStage,
    CueSubject,
};
use seam_core::is_jump_entry;
use seam_platform::CueSurface;

use super::*;

/// Between two pictures of a moving cue.
const FRAME: Duration = Duration::from_millis(10);
/// How long "Stay here" on another computer may take to be confirmed and still be answered.
const STAY_ANSWER: Duration = Duration::from_secs(2);
/// Where the cursor is read from the system, it gets this long to be put back first.
const CURSOR_SETTLE: Duration = Duration::from_millis(20);
/// The longest that a shutdown waits for the window to be taken down.
const STOP_WAIT: Duration = Duration::from_millis(300);

const STAY_NOT_ASKED: u8 = 0;
const STAY_ASKED_OFF: u8 = 1;
const STAY_ASKED_ON: u8 = 2;

enum Note {
    /// For the stage as it is.
    Show(CueEvent),
    /// The cursor is here. `order` sorts arrivals and departures that two threads report at
    /// once. `at` is where it was put; without it the system is asked, and `last` is the
    /// fallback.
    Arrived { order: u64, at: Option<(u32, CuePlace)>, last: (u32, f64, f64) },
    Left { order: u64 },
    Refused { code: &'static str, host: Option<HostId> },
    Stay(Option<HostId>),
    /// Take everything down, answer and end.
    Stop(Sender<()>),
}

pub(super) struct FocusCue {
    /// The option. The only thing an input thread looks at while it is off.
    on: AtomicBool,
    notes: OnceLock<Sender<Note>>,
    /// Whether the cursor was on this computer at the last look. Changed under the `hot` lock.
    here: AtomicBool,
    order: AtomicU64,
    /// Where a crossing with this epoch entered. Taken and set under the `hot` lock.
    entered: Mutex<Option<(u64, u32, CuePlace)>>,
    /// The Stay key was pressed here and its effect is not known yet.
    stay_asked: AtomicU8,
    stay_asked_ms: AtomicU64,
}

impl FocusCue {
    pub(super) fn new() -> Self {
        Self {
            on: AtomicBool::new(false),
            notes: OnceLock::new(),
            here: AtomicBool::new(true),
            order: AtomicU64::new(0),
            entered: Mutex::new(None),
            stay_asked: AtomicU8::new(STAY_NOT_ASKED),
            stay_asked_ms: AtomicU64::new(0),
        }
    }

    #[inline]
    fn is_on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// Never blocks. A thread that is gone is the same as a cue nobody sees.
    fn note(&self, note: Note) {
        if let Some(notes) = self.notes.get() {
            let _ = notes.send(note);
        }
    }

    /// This computer's displays changed.
    pub(super) fn screens(&self, displays: &[DisplayInfo]) {
        if self.is_on() {
            self.note(Note::Show(CueEvent::Screens(displays.to_vec())));
        }
    }

    /// The screen is being locked or goes to sleep.
    pub(super) fn clear(&self) {
        if self.is_on() {
            *self.entered.lock().unwrap_or_else(|e| e.into_inner()) = None;
            self.note(Note::Show(CueEvent::Clear));
        }
    }

    /// A hotkey pressed on this keyboard could not do what it was asked.
    pub(super) fn refused(&self, code: &'static str, host: Option<HostId>) {
        if self.is_on() {
            self.note(Note::Refused { code, host });
        }
    }

    /// The Stay key was pressed on this keyboard. The message waits until the pin really is as
    /// asked, which another computer may have to confirm.
    pub(super) fn stay_key(&self, wanted: bool, now_ms: u64) {
        if self.is_on() {
            self.stay_asked_ms.store(now_ms, Ordering::Relaxed);
            self.stay_asked.store(if wanted { STAY_ASKED_ON } else { STAY_ASKED_OFF }, Ordering::Release);
        }
    }

    /// The pin, as far as this computer knows: `stay` is what `FocusSession::staying_host` says.
    pub(super) fn stay_is(&self, stay: Option<(HostId, bool)>, now_ms: u64) {
        let asked = self.stay_asked.load(Ordering::Acquire);
        if asked == STAY_NOT_ASKED {
            return;
        }
        let late = now_ms.saturating_sub(self.stay_asked_ms.load(Ordering::Relaxed)) > STAY_ANSWER.as_millis() as u64;
        let pinned = stay.filter(|(_, auto)| !auto).map(|(host, _)| host);
        let done = pinned.is_some() == (asked == STAY_ASKED_ON);
        if (late || done) && self.stay_asked.swap(STAY_NOT_ASKED, Ordering::AcqRel) == asked && !late {
            self.note(Note::Stay(pinned));
        }
    }

    /// A grant from `from` puts the cursor on `display_id` at `(x, y)`. Remember where it came
    /// in, for [`sync`]. `asked` is the point the grant named: a jump names one of its own.
    pub(super) fn entering(&self, hot: &HotState, from: HostId, asked: (u32, f64, f64), at: (u32, f64, f64)) {
        if !self.is_on() {
            return;
        }
        let jump = hot.session.jump_stay_enabled() && is_jump_entry(&hot.local_displays, asked.0, asked.1, asked.2);
        let place = (!jump)
            .then(|| arrival_place(&hot.full_layout, hot.session.local_host(), from, at.0, at.1, at.2))
            .map(|place| (hot.session.focus().epoch, at.0, place));
        *self.entered.lock().unwrap_or_else(|e| e.into_inner()) = place;
    }
}

fn cursor_is_here(hot: &HotState) -> bool {
    hot.session.is_focus() && !hot.session.is_grabbed()
}

/// After a focus transition: did the cursor arrive here, or leave? `placed` is where it was put,
/// if it was.
pub(super) fn sync(shared: &SharedEngine, placed: Option<(u32, f64, f64)>) {
    let cue = &shared.focus_cue;
    if !cue.is_on() {
        return;
    }
    let note = {
        let hot = shared.hot.lock().unwrap_or_else(|e| e.into_inner());
        let here = cursor_is_here(&hot);
        if cue.here.swap(here, Ordering::Relaxed) == here {
            return;
        }
        let came = cue.entered.lock().unwrap_or_else(|e| e.into_inner()).take();
        let order = cue.order.fetch_add(1, Ordering::Relaxed) + 1;
        if !here {
            Note::Left { order }
        } else if hot.shutting_down || hot.input.blocked() || hot.session.is_screen_locked() {
            return;
        } else {
            let epoch = hot.session.focus().epoch;
            let at = came
                .filter(|(e, _, _)| *e == epoch)
                .map(|(_, display_id, place)| (display_id, place))
                .or_else(|| placed.map(|(display_id, x, y)| (display_id, CuePlace::Point { x, y })));
            Note::Arrived { order, at, last: hot.session.last_local_cursor() }
        }
    };
    cue.note(note);
}

/// The option changed, or the engine starts with it on.
pub(super) fn set_enabled(shared: &Arc<SharedEngine>, on: bool) {
    let cue = &shared.focus_cue;
    if !on {
        if cue.on.swap(false, Ordering::AcqRel) {
            cue.note(Note::Show(CueEvent::Enabled(false)));
        }
        return;
    }
    if cue.is_on() || shared.shutdown_done.load(Ordering::Acquire) {
        return;
    }
    // The thread exists from the first time the option is on. Idle, it only waits.
    cue.notes.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        let displays = Arc::clone(&shared.displays);
        let engine = Arc::downgrade(shared);
        let spawned = std::thread::Builder::new().name("seam-focus-cue".into()).spawn(move || {
            let run = std::panic::AssertUnwindSafe(|| Show::new(displays, engine).run(&rx));
            if std::panic::catch_unwind(run).is_err() {
                tracing::warn!("the focus cue failed; no more cues until Seam starts again");
            }
        });
        if let Err(err) = spawned {
            tracing::warn!(error = %err, "no thread for the focus cue");
        }
        tx
    });
    let screens = {
        let hot = shared.hot.lock().unwrap_or_else(|e| e.into_inner());
        cue.here.store(cursor_is_here(&hot), Ordering::Relaxed);
        hot.local_displays.clone()
    };
    cue.stay_asked.store(STAY_NOT_ASKED, Ordering::Release);
    cue.note(Note::Show(CueEvent::Screens(screens)));
    cue.note(Note::Show(CueEvent::Enabled(true)));
    cue.on.store(true, Ordering::Release);
}

/// Take the window down and end the thread. Bounded: a window that hangs is left behind.
pub(super) fn stop(shared: &SharedEngine) {
    shared.focus_cue.on.store(false, Ordering::Release);
    if let Some(notes) = shared.focus_cue.notes.get() {
        let (done_tx, done) = mpsc::channel();
        if notes.send(Note::Stop(done_tx)).is_ok() {
            let _ = done.recv_timeout(STOP_WAIT);
        }
    }
}

/// The thread's own state. Nothing in it is shared.
struct Show {
    stage: CueStage,
    started: Instant,
    displays: Arc<dyn Displays>,
    engine: Weak<SharedEngine>,
    surface: Option<Box<dyn CueSurface>>,
    /// The system has no way to show cues: do not ask again.
    unsupported: bool,
    still: bool,
    /// The cue on the screen: its id, its picture, and whether it is already fading out.
    shown: Option<(u64, CuePicture, bool)>,
    painted: Option<f32>,
    pixels: Vec<u32>,
    last_order: u64,
}

impl Show {
    fn new(displays: Arc<dyn Displays>, engine: Weak<SharedEngine>) -> Self {
        Self {
            stage: CueStage::new(),
            started: Instant::now(),
            displays,
            engine,
            surface: None,
            unsupported: false,
            still: false,
            shown: None,
            painted: None,
            pixels: Vec::new(),
            last_order: 0,
        }
    }

    fn run(mut self, notes: &Receiver<Note>) {
        loop {
            // Idle: no timer, no window, no work until something happens.
            let first = match self.wait() {
                None => notes.recv().map_err(|_| RecvTimeoutError::Disconnected),
                Some(wait) => notes.recv_timeout(wait),
            };
            match first {
                Ok(note) => {
                    if self.take(note) {
                        return;
                    }
                    // Only the last of a burst is worth a picture.
                    while let Ok(note) = notes.try_recv() {
                        if self.take(note) {
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.take_down();
                    return;
                }
            }
            self.present();
            if self.shown.is_some() {
                // Also the shortest time between two pictures when notes keep coming.
                std::thread::sleep(FRAME);
            }
        }
    }

    /// How long to wait for a note before the next picture. `None`: there is nothing to show.
    fn wait(&self) -> Option<Duration> {
        self.shown.as_ref()?;
        let plays_itself = self.surface.as_ref().is_some_and(|s| s.plays_itself());
        // A system that plays the cue needs no pictures, only to be told that it is over.
        Some(if plays_itself { FRAME * 5 } else { Duration::ZERO })
    }

    fn now(&self) -> Duration {
        self.started.elapsed()
    }

    /// Returns whether it was the last note.
    fn take(&mut self, note: Note) -> bool {
        let event = match note {
            Note::Show(event) => event,
            Note::Arrived { order, at, last } => {
                if order < self.last_order {
                    return false;
                }
                self.last_order = order;
                let (display_id, place) = at.unwrap_or_else(|| {
                    std::thread::sleep(CURSOR_SETTLE);
                    let (id, x, y) = self.surface().and_then(|s| s.cursor()).unwrap_or(last);
                    (id, CuePlace::Point { x, y })
                });
                CueEvent::Arrived { display_id, place }
            }
            Note::Left { order } => {
                if order < self.last_order {
                    return false;
                }
                self.last_order = order;
                CueEvent::Left
            }
            Note::Refused { code, host } => {
                let (name, state) = self.describe(host);
                let Some(text) = refusal_text(code, &name, state) else { return false };
                self.message(CueIcon::Refused, text)
            }
            Note::Stay(Some(host)) => {
                let (name, _) = self.describe(Some(host));
                self.message(CueIcon::Pinned, stay_text(Some(&name)))
            }
            Note::Stay(None) => self.message(CueIcon::Free, stay_text(None)),
            Note::Stop(done) => {
                self.take_down();
                let _ = done.send(());
                return true;
            }
        };
        let now = self.now();
        self.stage.handle(event, now);
        false
    }

    /// A message stands on the display with the cursor, if the cursor is here.
    fn message(&mut self, icon: CueIcon, text: String) -> CueEvent {
        let here = self.engine.upgrade().is_some_and(|e| e.focus_cue.here.load(Ordering::Relaxed));
        let display_id = if here { self.surface().and_then(|s| s.cursor()).map(|c| c.0) } else { None };
        CueEvent::Notice { icon, text, display_id }
    }

    /// A computer's name, and why it may not take the cursor.
    fn describe(&self, host: Option<HostId>) -> (String, CueHostState) {
        let (Some(host), Some(engine)) = (host, self.engine.upgrade()) else {
            return (String::new(), CueHostState::Offline);
        };
        let (name, online, slept) = {
            let state = engine.state.lock().unwrap_or_else(|e| e.into_inner());
            match state.peers.get(&host) {
                Some(peer) => (peer.host.name.clone(), peer.online, peer.sleep_disconnect),
                None if host == state.local_host.id => (state.local_host.name.clone(), true, None),
                None => (String::new(), false, None),
            }
        };
        let status = slept
            .unwrap_or_else(|| engine.hot.lock().unwrap_or_else(|e| e.into_inner()).input.hosts.status(host));
        let state = if status == InputAvailability::Asleep {
            CueHostState::Asleep
        } else if online {
            CueHostState::Busy
        } else {
            CueHostState::Offline
        };
        (name, state)
    }

    fn surface(&mut self) -> Option<&mut Box<dyn CueSurface>> {
        if self.surface.is_none() && !self.unsupported {
            self.surface = self.displays.cue_surface();
            self.unsupported = self.surface.is_none();
        }
        self.surface.as_mut()
    }

    /// Bring the screen to what the stage says now.
    fn present(&mut self) {
        let now = self.now();
        let Some(mut light) = self.stage.light(now) else {
            self.take_down();
            return;
        };
        let Some(cue) = self.stage.live().cloned() else { return };
        if self.shown.as_ref().is_none_or(|(id, _, _)| *id != cue.id) {
            self.painted = None;
            let picture = match &cue.subject {
                CueSubject::Arrival(place) => Some(CuePicture::arrival(&cue.screen, *place)),
                CueSubject::Notice { icon, text } => {
                    let px = CuePicture::text_px(&cue.screen);
                    self.surface()
                        .and_then(|s| s.text(text, px))
                        .and_then(|mask| CuePicture::notice(&cue.screen, *icon, mask))
                }
            };
            let ready = picture.filter(|picture| self.surface().is_some_and(|s| s.begin(&cue, picture)));
            let Some(picture) = ready else {
                self.give_up();
                return;
            };
            self.still = self.surface().is_some_and(|s| s.reduced_motion());
            self.shown = Some((cue.id, picture, false));
        }
        let (Some(surface), Some((_, picture, fading))) = (self.surface.as_mut(), self.shown.as_mut()) else { return };
        if surface.plays_itself() {
            if cue.is_leaving() && !*fading {
                *fading = true;
                surface.fade_out(seam_core::cue::LEAVE_FADE.as_millis() as u32);
            }
            return;
        }
        if self.still {
            light.spread = 1.0;
        }
        let repaint = self.painted.is_none_or(|spread| picture.moves() && spread != light.spread);
        if repaint {
            picture.paint(light.spread, &mut self.pixels);
            self.painted = Some(light.spread);
        }
        if !surface.draw(repaint.then_some(&self.pixels[..]), light.opacity) {
            self.give_up();
        }
    }

    fn give_up(&mut self) {
        tracing::debug!("a focus cue could not be shown");
        self.stage.drop_live();
        self.take_down();
    }

    fn take_down(&mut self) {
        if self.shown.take().is_some() || self.painted.is_some() {
            self.painted = None;
            self.pixels = Vec::new();
            if let Some(surface) = self.surface.as_mut() {
                surface.end();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seam_core::layout::Edge;
    use seam_proto::Placement;
    use uuid::Uuid;

    fn test_engine() -> (Engine, crate::mock::MockHandle, PathBuf) {
        let display = DisplayInfo {
            id: 1,
            name: "Primary".into(),
            local_x: 0,
            local_y: 0,
            width: 800,
            height: 600,
            scale: 1.0,
            primary: true,
        };
        let (mock, backend) = crate::mock::MockPlatform::with_os(Os::Windows, vec![display]);
        let dir = std::env::temp_dir().join(format!("seam-cue-unit-{}", Uuid::new_v4()));
        let opts = EngineStartOptions {
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            enable_mdns: false,
            ..EngineStartOptions::default()
        };
        let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
        let mut options = engine.snapshot().options;
        options.focus_cue = true;
        engine.set_options(options);
        (engine, mock, dir)
    }

    #[test]
    fn a_refused_entry_shows_no_arrival_cue_and_does_not_mark_cursor_here() {
        let (engine, mock, dir) = test_engine();
        let shared = &engine.shared;
        let peer = Uuid::new_v4();
        let local = shared.hot.lock().unwrap().session.local_host();
        shared.focus_cue.here.store(false, Ordering::Relaxed);
        let effects = {
            let mut hot = shared.hot.lock().unwrap();
            let _ = hot.session.set_capture_active(true, |_| true);
            let _ = hot.session.on_focus_message(FocusState { host: peer, driver: peer, epoch: 1 }, |_| true);
            let actions = hot.session.on_focus_grant_at(
                FocusState { host: local, driver: peer, epoch: 2 },
                1,
                0.0,
                200.0,
                100,
            );
            shared.focus_cue.entering(&hot, peer, (1, 0.0, 200.0), (1, 0.0, 200.0));
            resolve_focus_actions(&mut hot, actions)
        };
        mock.reject_next_entry();
        assert!(!effects.execute_on_inject_thread(shared));
        assert!(!shared.focus_cue.here.load(Ordering::Relaxed));
        std::thread::sleep(Duration::from_millis(80));
        assert!(mock.cue_screen().cues().is_empty(), "{:?}", mock.cue_screen().cues());
        engine.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_concurrent_sync_without_a_warp_keeps_the_recorded_edge_arrival() {
        let (engine, mock, dir) = test_engine();
        let shared = &engine.shared;
        let peer = Uuid::new_v4();
        let local = shared.hot.lock().unwrap().session.local_host();
        shared.focus_cue.here.store(false, Ordering::Relaxed);
        {
            let mut hot = shared.hot.lock().unwrap();
            let _ = hot.session.set_capture_active(true, |_| true);
            hot.full_layout = Layout::new(
                1,
                local,
                vec![
                    Placement { host: peer, display_id: 1, gx: -800, gy: 0, w: 800, h: 600 },
                    Placement { host: local, display_id: 1, gx: 0, gy: 0, w: 800, h: 600 },
                ],
            );
            let _ = hot.session.on_focus_message(FocusState { host: peer, driver: peer, epoch: 1 }, |_| true);
            let _ = hot.session.on_focus_grant_at(
                FocusState { host: local, driver: peer, epoch: 2 },
                1,
                0.0,
                200.0,
                100,
            );
            shared.focus_cue.entering(&hot, peer, (1, 0.0, 200.0), (1, 0.0, 200.0));
        }
        // Another thread runs `sync(shared, None)` before the inject thread reaches its own.
        sync(shared, None);
        let deadline = Instant::now() + Duration::from_secs(2);
        while mock.cue_screen().cues().is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let cues = mock.cue_screen().cues();
        assert_eq!(cues.len(), 1, "{cues:?}");
        assert_eq!(
            cues[0].subject,
            CueSubject::Arrival(CuePlace::Edge { edge: Edge::Left, at: 200.0 }),
        );
        engine.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
