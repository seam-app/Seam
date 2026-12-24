//! File dragging: the engine's side. The table of drags and every rule about them live in
//! `clipboard::file_drag`; this file carries the announcement, hands `FileDragStart` to the
//! table with the one fact only the focus session knows, and gives the entry points the
//! crossing code will call.
//!
//! With `options.fileDrag` off nothing here sends a byte: a peer is told nothing on connect,
//! and none of the four messages goes to a peer that has not announced a limit.

use std::path::PathBuf;

use seam_proto::Button;

use super::*;
use crate::clipboard::file_drag::{DragReason, DragSource};

/// A peer connected: announce this computer's limit, if dragging is on. What the peer said on
/// an earlier connection no longer counts. Runs on the inject thread.
pub(super) fn greet(shared: &SharedEngine, peer: HostId, sender: &PeerHandle) {
    let sender = sender.clone();
    shared
        .clipboard
        .file_drags()
        .greet(peer, Arc::new(move |message| sender.send(message).is_ok()));
}

/// The connection ended: what the peer announced is forgotten, and its drags end.
pub(super) fn forget(shared: &SharedEngine, peer: HostId) {
    shared.clipboard.file_drags().forget(peer);
}

/// A `Motion` that is the announcement of a peer's limit, not motion. Returns whether it was
/// one. A computer with dragging off still swallows it: it is not motion for anybody.
pub(super) fn receive_note(shared: &SharedEngine, from: HostId, motion: &Motion) -> bool {
    let Some(limit_mb) = seam_core::file_drag::limit_from_beacon(motion) else {
        return false;
    };
    shared.clipboard.file_drags().heard(from, limit_mb);
    true
}

/// `FileDragStart` came in the motion stream. It counts only from the computer that sent the
/// grant of the focus this computer holds now, and only shortly after that grant.
pub(super) fn receive_start(
    shared: &SharedEngine,
    from: HostId,
    drag_id: u64,
    epoch: u64,
    button: Button,
    total_bytes: u64,
    file_count: u32,
) {
    let drags = shared.clipboard.file_drags();
    if !drags.is_on() {
        return;
    }
    let granted = {
        let hot = shared.hot.lock().expect("hot lock");
        hot.session.accepts_handoff_motion(from, shared.monotonic_ms()) && hot.session.focus().epoch == epoch
    };
    drags.on_start(from, drag_id, epoch, button, total_bytes, file_count, granted);
}

impl Engine {
    /// A drag of files has just crossed to the computer that holds the cursor now: tell it,
    /// right behind the grant, and offer the list. The crossing code calls this (or
    /// [`Self::file_drag_begin_with`]) after it has sent the grant; nothing calls it yet.
    pub fn file_drag_begin(&self, paths: &[PathBuf]) -> Result<u64, DragReason> {
        let drags = self.shared.clipboard.file_drags();
        let (peer, _) = self.file_drag_target().ok_or(DragReason::Off)?;
        let (limit, _) = drags.limit_bytes_with(peer).ok_or(DragReason::Off)?;
        self.file_drag_begin_with(DragSource::from_paths(paths, limit)?)
    }

    /// The same with a source that is already listed. Tests use it with made-up files.
    #[doc(hidden)]
    pub fn file_drag_begin_with(&self, source: DragSource) -> Result<u64, DragReason> {
        let drags = self.shared.clipboard.file_drags();
        let (peer, epoch) = self.file_drag_target().ok_or(DragReason::Off)?;
        // The table sends the start itself, through the connection whose announcement it
        // holds: never through whatever route to that computer exists by now.
        let drag_id = drags.begin(peer, epoch, source)?;
        if !drags.announce(drag_id) {
            return Err(DragReason::Link);
        }
        Ok(drag_id)
    }

    /// The computer the cursor is on and the focus it holds, when that is another computer
    /// which this one drives.
    fn file_drag_target(&self) -> Option<(HostId, u64)> {
        let hot = self.shared.hot.lock().expect("hot lock");
        let focus = hot.session.focus();
        (!hot.session.is_focus() && hot.session.drives_focus() && hot.peer_routes.contains_key(&focus.host))
            .then_some((focus.host, focus.epoch))
    }

    /// The hand let go on this computer: the files dragged here with the focus it holds go to
    /// `Downloads/Seam`. Returns whether there was such a drag.
    pub fn file_drag_drop(&self) -> bool {
        let epoch = {
            let hot = self.shared.hot.lock().expect("hot lock");
            if !hot.session.is_focus() {
                return false;
            }
            hot.session.focus().epoch
        };
        self.shared.clipboard.file_drags().dropped_here(epoch)
    }

    /// The table of drags, for the crossing code and for tests.
    #[doc(hidden)]
    pub fn file_drags(&self) -> Arc<crate::clipboard::file_drag::FileDrags> {
        Arc::clone(self.shared.clipboard.file_drags())
    }
}

#[cfg(test)]
impl Engine {
    /// The focus this computer believes in: its epoch.
    pub(crate) fn file_drag_focus_epoch(&self) -> u64 {
        self.shared.hot.lock().expect("hot lock").session.focus().epoch
    }

    /// Send `message` to `to` over the real link, whatever the table thinks of it: what a
    /// computer that does not keep the rules would do.
    pub(crate) fn file_drag_send_raw(&self, to: HostId, message: Message) -> bool {
        let hot = self.shared.hot.lock().expect("hot lock");
        hot.peer_routes.get(&to).is_some_and(|(_, sender)| sender.send(message).is_ok())
    }
}
