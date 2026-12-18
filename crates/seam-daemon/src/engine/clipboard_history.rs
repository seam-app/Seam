//! Clipboard history: the engine's side. What is kept is decided in `clipboard::history`; this
//! file names the computers for the window, and opens the list with a hotkey.
//!
//! The history is never part of the snapshot, the logs or the diagnostics. The window asks for
//! it while it shows it.

use base64::Engine as _;
use seam_clipboard::history::{HistoryKind, HistorySource};
use seam_core::hotkeys::Hotkeys;

use super::jump_stay::Cue;
use super::*;
use crate::types::{ClipboardHistoryItem, ClipboardHistorySource};

/// Two more notes of the kind of `seam_core::StayNote`: a `Motion` with epoch and sequence
/// number zero, which every version ignores unless it knows the code.
const KNOWS_HISTORY_CODE: f64 = 20.0;
const OPEN_HISTORY_CODE: f64 = 21.0;

fn note(code: f64) -> Message {
    Message::Motion(Motion { epoch: 0, seq: 0, cum_dx: code, cum_dy: 0.0 })
}

/// The hotkeys that are live with these options. The one for the history is live only while the
/// history is on: otherwise its keys belong to the app in front, as if Seam had no such hotkey.
pub(super) fn live_hotkeys(options: &Options) -> Hotkeys {
    let mut hotkeys = options.hotkeys.clone();
    if !options.clipboard_history {
        hotkeys.clipboard.0 = None;
    }
    hotkeys
}

/// Say "this computer can open its list when asked". Older computers ignore it. What the peer
/// said on an earlier connection no longer counts.
pub(super) fn greet(hot: &mut HotState, peer: HostId, sender: &PeerHandle) {
    hot.history_peers.remove(&peer);
    if hot.session.jump_stay_enabled() {
        let _ = sender.send(note(KNOWS_HISTORY_CODE));
    }
}

/// A `Motion` that is a note about the history, not motion. Returns whether it was one.
pub(super) fn receive_note(shared: &SharedEngine, hot: &mut HotState, from: HostId, motion: &Motion) -> bool {
    if motion.epoch != 0 || motion.seq != 0 || !hot.session.jump_stay_enabled() {
        return false;
    }
    if motion.cum_dx == KNOWS_HISTORY_CODE {
        hot.history_peers.insert(from);
    } else if motion.cum_dx == OPEN_HISTORY_CODE {
        // Only while the cursor is here, and from a computer of this Space that is connected.
        if hot.session.is_focus() && hot.peer_routes.contains_key(&from) {
            let _ = shared.events_tx.send(EngineEvent::OpenClipboardHistory);
        }
    } else {
        return false;
    }
    true
}

impl HotState {
    /// The hotkey of the list was pressed here. The list opens on the computer the cursor is
    /// on, because that is where the user is going to paste.
    pub(super) fn open_history(&self) -> (Vec<FocusAction>, Option<Cue>) {
        if self.session.is_focus() {
            return (Vec::new(), Cue::open_history());
        }
        let host = self.session.focus().host;
        if !self.peer_routes.contains_key(&host) {
            return (Vec::new(), Cue::new("clipboard:unavailable", Some(host)));
        }
        if !self.session.drives_focus() {
            return (Vec::new(), Cue::new("clipboard:notDriving", Some(host)));
        }
        if !self.history_peers.contains(&host) {
            return (Vec::new(), Cue::new("clipboard:old", Some(host)));
        }
        (vec![FocusAction::SendTcp { to: host, message: note(OPEN_HISTORY_CODE) }], None)
    }
}

impl Engine {
    /// What this computer's clipboard held lately, newest first. Empty while the option is off.
    pub fn clipboard_history(&self) -> Vec<ClipboardHistoryItem> {
        let items = self.shared.clipboard.history();
        if items.is_empty() {
            return Vec::new();
        }
        let names: HashMap<String, String> = {
            let state = self.shared.state.lock().expect("state lock");
            state.peers.iter().map(|(id, peer)| (id.to_string(), peer.host.name.clone())).collect()
        };
        items
            .into_iter()
            .map(|(item, age_ms)| ClipboardHistoryItem {
                id: item.id,
                kind: match item.kind {
                    HistoryKind::Text => "text",
                    HistoryKind::Image => "image",
                },
                preview: item.preview,
                source: match item.source {
                    HistorySource::ThisComputer => ClipboardHistorySource { local: true, name: None },
                    HistorySource::Computer(id) => {
                        ClipboardHistorySource { local: false, name: names.get(&id).cloned() }
                    }
                },
                age_ms,
                bytes: item.bytes as u64,
                width: item.size.map(|size| size.0),
                height: item.size.map(|size| size.1),
                thumbnail: item.thumbnail.map(|png| {
                    format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&*png))
                }),
                restorable: item.restorable,
            })
            .collect()
    }

    /// Put an item back on this computer's clipboard. From there it is shared like any copy.
    pub fn restore_clipboard_item(&self, id: u64) -> Result<()> {
        self.shared.clipboard.restore_from_history(id)
    }

    pub fn remove_clipboard_item(&self, id: u64) {
        self.shared.clipboard.remove_from_history(id);
    }

    pub fn clear_clipboard_history(&self) {
        self.shared.clipboard.clear_history();
    }
}
