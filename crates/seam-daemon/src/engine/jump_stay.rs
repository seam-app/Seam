//! Jump keys and "Stay here": the engine's side. The decisions are in `seam_core`
//! (`FocusSession::jump_to`, `set_stay`, `hotkeys`).

use seam_core::hotkeys::{jump_choice, jump_order, merge_jump_order, Chord, JumpChoice, HotkeyAction};
use seam_core::{is_jump_entry, jump_entry, JumpRefusal, StayNote, Target};

use super::*;
use crate::types::StaySnapshot;

/// `SEAM_HOTKEY_MASK=off` stops Seam from pressing the mask key with a hotkey, for
/// comparing on hardware.
fn mask_enabled() -> bool {
    !matches!(std::env::var("SEAM_HOTKEY_MASK").ok().as_deref(), Some("off" | "0"))
}

/// The longest that Settings may hold the hotkeys off while it waits for a combination.
const RECORDING_PAUSE: Duration = Duration::from_secs(30);

/// Whether this engine knows jump keys and the pin. Always, except in a test that plays an
/// older computer.
pub(super) fn enabled(start_opts: &EngineStartOptions) -> bool {
    #[cfg(test)]
    if !start_opts.jump_stay {
        return false;
    }
    let _ = start_opts;
    true
}

pub(super) fn configure(session: &mut FocusSession, start_opts: &EngineStartOptions, options: &Options) {
    session.set_jump_stay(enabled(start_opts));
    session.set_hotkeys(clipboard_history::live_hotkeys(options));
    session.set_hotkey_mask(mask_enabled());
}

/// A short message for the user: a hotkey could not do what it was asked.
pub(super) struct Cue {
    code: &'static str,
    host: Option<HostId>,
}

const OPEN_HISTORY: &str = "clipboard:open";

impl Cue {
    pub(super) fn new(code: &'static str, host: Option<HostId>) -> Option<Self> {
        Some(Self { code, host })
    }

    /// Not a message: the window opens on the clipboard history.
    pub(super) fn open_history() -> Option<Self> {
        Self::new(OPEN_HISTORY, None)
    }

    pub(super) fn send(self, shared: &SharedEngine) {
        if self.code == OPEN_HISTORY {
            let _ = shared.events_tx.send(EngineEvent::OpenClipboardHistory);
            return;
        }
        let _ = shared.events_tx.send(EngineEvent::Cue { code: self.code.to_string(), host: self.host });
        shared.focus_cue.refused(self.code, self.host);
    }
}

impl HotState {
    /// The Space as `state` has it now: its computers, their displays and the layout.
    pub(super) fn set_space(&mut self, state: &EngineState) {
        self.peer_displays = state.peers.iter().map(|(id, peer)| (*id, peer.host.displays.clone())).collect();
        self.set_layout(state.layout.clone());
    }

    /// Number the computers for the jump hotkeys after the layout or the Space changed.
    pub(super) fn renumber(&mut self) {
        let local = self.session.local_host();
        let live = jump_order(&self.full_layout);
        self.jump_order =
            merge_jump_order(&self.jump_order, &live, |host| host == local || self.peer_displays.contains_key(&host));
    }

    /// Whether the cursor can be sent to `host` now: what an edge crossing asks as well.
    fn can_take_cursor(&self, host: HostId) -> bool {
        host == self.session.local_host()
            || (self.peer_routes.contains_key(&host)
                && self.effective_layout.placements.iter().any(|p| p.host == host))
    }

    /// The hotkey `action` was pressed on this computer's keyboard. Returns what to do, and
    /// what to tell the user when it cannot be done. Called with the key event's lock held, so
    /// a jump is one step with the key that asked for it.
    pub(super) fn run_hotkey(&mut self, action: HotkeyAction) -> (Vec<FocusAction>, Option<Cue>) {
        if action == HotkeyAction::Stay {
            let pinned = self.session.staying_host().is_some_and(|(_, auto)| !auto);
            return self.ask_stay(!pinned);
        }
        if action == HotkeyAction::Clipboard {
            return self.open_history();
        }
        self.return_fix.cancel();
        let order = self.jump_order.clone();
        let choice = jump_choice(action, &order, self.session.focus().host, self.session.back_host(), |host| {
            self.can_take_cursor(host)
        });
        #[cfg(test)]
        if matches!(action, HotkeyAction::Jump(_)) {
            let local = self.session.local_host();
            let slot = order.iter().position(|id| *id == local);
            let target = match &choice {
                JumpChoice::To(host) if *host == local => "keyboard",
                JumpChoice::To(host) if *host == self.session.focus().host => "current remote",
                JumpChoice::To(_) => "other remote",
                JumpChoice::NoSuchComputer => "missing",
                JumpChoice::Unavailable(_) => "unavailable",
                JumpChoice::Nowhere => "none",
            };
            super::JUMP_AT_KEY.set(Some((slot, target)));
        }
        let host = match choice {
            JumpChoice::To(host) => host,
            JumpChoice::NoSuchComputer => return (Vec::new(), Cue::new("jump:noComputer", None)),
            JumpChoice::Unavailable(host) => return (Vec::new(), Cue::new("jump:unavailable", Some(host))),
            JumpChoice::Nowhere => {
                let code = if action == HotkeyAction::Back { "jump:noBack" } else { "jump:alone" };
                return (Vec::new(), Cue::new(code, None));
            }
        };
        let target = if host == self.session.local_host() {
            let (display_id, x, y) = self.session.last_local_cursor();
            Some(Target { host, display_id, x, y })
        } else {
            self.peer_displays.get(&host).and_then(|displays| jump_entry(host, displays)).or_else(|| {
                // No display list yet: the middle of its first display in the layout.
                let place = self.full_layout.placements.iter().find(|p| p.host == host)?;
                Some(Target { host, display_id: place.display_id, x: f64::from(place.w / 2), y: f64::from(place.h / 2) })
            })
        };
        let Some(target) = target else {
            return (Vec::new(), Cue::new("jump:unavailable", Some(host)));
        };
        let available = self.can_take_cursor(host);
        match self.session.jump_to(target, |_| available) {
            Ok(actions) => (actions, None),
            Err(JumpRefusal::ButtonHeld) => (Vec::new(), Cue::new("jump:drag", None)),
            Err(JumpRefusal::Unavailable) => (Vec::new(), Cue::new("jump:unavailable", Some(host))),
            Err(JumpRefusal::NoCapture) => (Vec::new(), Cue::new("jump:noCapture", None)),
        }
    }

    /// Turn the pin of the computer the cursor is on to `on`: here, or by asking it.
    pub(super) fn ask_stay(&mut self, on: bool) -> (Vec<FocusAction>, Option<Cue>) {
        if !self.session.jump_stay_enabled() {
            return (Vec::new(), None);
        }
        if self.session.is_focus() {
            self.session.set_stay(on);
            return (Vec::new(), None);
        }
        let host = self.session.focus().host;
        if !self.peer_routes.contains_key(&host) {
            return (Vec::new(), Cue::new("stay:unavailable", Some(host)));
        }
        if !self.session.peer_understands_stay(host) {
            // An older Seam there would keep crossing: say so rather than pretend.
            return (Vec::new(), Cue::new("stay:old", Some(host)));
        }
        if !self.session.drives_focus() {
            return (Vec::new(), Cue::new("stay:notDriving", Some(host)));
        }
        let ask = FocusAction::SendTcp { to: host, message: Message::Motion(StayNote::Request(on).into_motion()) };
        (vec![ask], None)
    }

    /// Where a granted cursor lands: a jump names the middle of the main display, and this
    /// computer puts the cursor where it last was instead.
    pub(super) fn landing(&self, display_id: u32, x: f64, y: f64) -> (u32, f64, f64) {
        if !self.session.jump_stay_enabled() || !is_jump_entry(&self.local_displays, display_id, x, y) {
            return (display_id, x, y);
        }
        let last = self.session.last_local_cursor();
        if self.local_displays.iter().any(|d| d.id == last.0) {
            last
        } else {
            (display_id, x, y)
        }
    }

    fn stay_snapshot(&self) -> Option<StaySnapshot> {
        self.session.staying_host().map(|(host, auto)| StaySnapshot { host, auto })
    }
}

/// Say "this computer understands the pin, and this is its state" to a peer that has just
/// connected. Older computers ignore it.
pub(super) fn greet(hot: &HotState, sender: &PeerHandle) {
    if hot.session.jump_stay_enabled() {
        let _ = sender.send(Message::Motion(StayNote::State(hot.session.stay()).into_motion()));
    }
}

/// A `Motion` that is a note about the pin, not motion. Returns whether it was one.
pub(super) fn receive_note(shared: &SharedEngine, hot: &mut HotState, from: HostId, motion: &Motion) -> bool {
    let Some(note) = StayNote::read(motion) else {
        return false;
    };
    if !hot.session.jump_stay_enabled() {
        // As 0.8.5: sequence number zero is never applied.
        return true;
    }
    match note {
        StayNote::State(stay) => {
            if hot.session.on_peer_stay(from, stay) {
                let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
            }
            shared.focus_cue.stay_is(hot.session.staying_host(), shared.monotonic_ms());
        }
        StayNote::Request(on) => {
            if hot.peer_routes.contains_key(&from) {
                hot.session.on_stay_request(from, on);
            }
            // Answer in every case, so the asker shows what is true.
            tell(shared, hot, true);
        }
    }
    true
}

/// Tell every peer this computer's pin state if it changed since they were last told.
///
/// The pin ends by itself in many places (see `FocusSession::set_focus`), so this is called
/// after every focus transition and from the periodic safety loop rather than from each of them.
pub(super) fn sync(shared: &SharedEngine) {
    let mut hot = shared.hot.lock().unwrap_or_else(|e| e.into_inner());
    tell(shared, &mut hot, false);
}

fn tell(shared: &SharedEngine, hot: &mut HotState, always: bool) {
    let stay = hot.session.stay();
    let shown = hot.stay_snapshot();
    let changed = hot.stay_told != stay;
    if changed || always {
        hot.stay_told = stay;
        let note = Message::Motion(StayNote::State(stay).into_motion());
        for (_, sender) in hot.peer_routes.values() {
            let _ = sender.send(note.clone());
        }
    }
    if changed || hot.stay_shown != shown {
        hot.stay_shown = shown;
        let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
    }
    shared.focus_cue.stay_is(hot.session.staying_host(), shared.monotonic_ms());
}

impl Engine {
    /// Give `action` (`"jump1"`..`"jump9"`, `"next"`, `"previous"`, `"back"`, `"stay"`, `"clipboard"`) the
    /// combination `chord` (`"Ctrl+Alt+Shift+Digit1"`), or none. The error is a code for the
    /// UI: `hotkey:unknown`, `hotkey:needsModifier`, `hotkey:reserved`,
    /// `hotkey:inUse:<action>`.
    pub fn set_hotkey(&self, action: &str, chord: Option<&str>) -> std::result::Result<(), String> {
        let action: HotkeyAction = action.parse().map_err(|_| "hotkey:unknown".to_string())?;
        let chord = match chord {
            Some(text) => Some(text.parse::<Chord>().map_err(|e| e.to_string())?),
            None => None,
        };
        self.change_hotkeys(|hotkeys| hotkeys.assign(action, chord).map_err(|e| e.to_string()))
    }

    /// Give `action` its default combination again, or every action when `None`.
    pub fn reset_hotkey(&self, action: Option<&str>) -> std::result::Result<(), String> {
        let Some(action) = action else {
            return self.change_hotkeys(|hotkeys| {
                *hotkeys = seam_core::hotkeys::Hotkeys::default();
                Ok(())
            });
        };
        let action: HotkeyAction = action.parse().map_err(|_| "hotkey:unknown".to_string())?;
        self.change_hotkeys(|hotkeys| hotkeys.reset(action).map_err(|e| e.to_string()))
    }

    fn change_hotkeys(
        &self,
        change: impl FnOnce(&mut seam_core::hotkeys::Hotkeys) -> std::result::Result<(), String>,
    ) -> std::result::Result<(), String> {
        let save_snap = {
            let mut state = self.shared.state.lock().expect("state lock");
            let mut hotkeys = state.config.options.hotkeys.clone();
            change(&mut hotkeys)?;
            state.config.options.hotkeys = hotkeys;
            let live = clipboard_history::live_hotkeys(&state.config.options);
            self.shared.hot.lock().expect("hot lock").session.set_hotkeys(live);
            state.next_config_snapshot()
        };
        self.shared.persister.schedule(save_snap.0, save_snap.1);
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        Ok(())
    }

    /// While Settings waits for a new combination no hotkey fires, so that the page sees the
    /// keys. The emergency release keeps working, and the pause ends by itself after
    /// [`RECORDING_PAUSE`] if the page never reports back.
    pub fn record_hotkeys(&self, recording: bool) {
        let until = recording.then(|| self.shared.monotonic_ms() + RECORDING_PAUSE.as_millis() as u64);
        self.shared.hot.lock().expect("hot lock").session.pause_hotkeys(until);
    }

    /// "Stay here" from the tray or the window: pin the cursor to the computer it is on, or
    /// let it go. The error is a code for the UI (`stay:old`, `stay:notDriving`,
    /// `stay:unavailable`).
    pub fn set_stay(&self, on: bool) -> std::result::Result<(), String> {
        let (effects, cue) = {
            let mut hot = self.shared.hot.lock().expect("hot lock");
            let (actions, cue) = hot.ask_stay(on);
            (resolve_focus_actions(&mut hot, actions), cue)
        };
        effects.execute(&self.shared);
        sync(&self.shared);
        match cue {
            Some(cue) => Err(cue.code.to_string()),
            None => Ok(()),
        }
    }
}

/// The parts of the snapshot that belong to these features.
pub(super) fn snapshot(hot: &HotState) -> (Option<StaySnapshot>, Vec<HostId>) {
    (hot.stay_snapshot(), hot.jump_order.clone())
}
