//! The X11 clipboard: the `CLIPBOARD` selection, as text, HTML, PNG images and file lists.
//!
//! An X clipboard is not stored anywhere: the program that copied owns the selection and answers
//! every paste itself. So this backend runs one thread that owns a hidden window, answers
//! requests for what Seam put on the clipboard, asks the current owner when Seam reads, and
//! hears about every change of owner through the XFIXES extension (no polling).
//!
//! Data larger than one request travels in pieces (the ICCCM `INCR` mechanism), in both
//! directions.
//!
//! The same backend serves a GNOME Wayland session, because Mutter mirrors the Wayland clipboard
//! to XWayland. KDE and wlroots sessions need the data-control protocol instead, which is not
//! built (see the Linux section of `ARCHITECTURE.md`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, Atom, ConnectionExt as _, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use crate::x11_formats::{
    decode_html, decode_text, encode_latin1, format_gnome_copied_files, format_paths_as_text, format_uri_list,
    parse_gnome_copied_files, parse_uri_list, plan_read, plan_read_without_files, target, ReadPlan,
};
use crate::{marks, validate_png_bytes, ClipboardBackend, ClipboardContent, MarkedContent, MAX_INLINE_CLIPBOARD_BYTES};

/// Larger answers go in pieces. Well under the smallest request limit an X server may have.
const INCR_THRESHOLD: usize = 128 * 1024;
const INCR_CHUNK: usize = 128 * 1024;
/// How long the owner of the clipboard gets to answer, and each piece of a long answer to arrive.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// A paste that stopped asking for pieces is forgotten after this.
const OUTGOING_TIMEOUT: Duration = Duration::from_secs(60);
/// Long answers under way at one time, and the bytes they keep alive. A program that asks for a
/// large clipboard again and again and never takes the pieces must not make Seam keep every
/// copy: beyond these the transfer that was idle longest is dropped.
const OUTGOING_MOST: usize = 16;
const OUTGOING_MOST_BYTES: usize = 2 * MAX_INLINE_CLIPBOARD_BYTES;

enum Command {
    Read(Sender<Result<Option<MarkedContent>>>),
    Write(Box<ClipboardContent>, Sender<Result<()>>),
}

struct Shared {
    conn: RustConnection,
    window: Window,
    wake: Atom,
    stop: AtomicBool,
    watcher: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Shared {
    fn wake(&self) {
        let event = xproto::ClientMessageEvent::new(32, self.window, self.wake, [0u32; 5]);
        let _ = self.conn.send_event(false, self.window, xproto::EventMask::NO_EVENT, event);
        let _ = self.conn.flush();
    }
}

pub struct X11Clipboard {
    shared: Arc<Shared>,
    commands: Mutex<Sender<Command>>,
    thread: Option<JoinHandle<()>>,
}

/// What Seam owns on the clipboard: the content, and its bytes for every target it answers.
struct Owned {
    content: ClipboardContent,
    data: Vec<(Atom, Atom, Arc<Vec<u8>>)>,
}

/// One long answer on its way to a pasting program, piece by piece.
struct Outgoing {
    requestor: Window,
    property: Atom,
    kind: Atom,
    data: Arc<Vec<u8>>,
    offset: usize,
    touched: Instant,
}

struct Worker {
    shared: Arc<Shared>,
    commands: Receiver<Command>,
    changes: Sender<()>,
    clipboard: Atom,
    incr: Atom,
    targets: Atom,
    timestamp: Atom,
    transfer: Atom,
    names: HashMap<&'static str, Atom>,
    owned: Option<Owned>,
    /// Counts the notices that the clipboard changed hands.
    owner_changes: u64,
    /// The server's time at which Seam became the owner, for the `TIMESTAMP` target. Zero until
    /// the server has said so.
    owned_since: u32,
    outgoing: Vec<Outgoing>,
}

const KNOWN_TARGETS: [&str; 13] = [
    target::TARGETS,
    target::TIMESTAMP,
    target::UTF8_STRING,
    target::TEXT_PLAIN_UTF8,
    target::TEXT_PLAIN,
    target::STRING,
    target::TEXT,
    target::TEXT_HTML,
    target::IMAGE_PNG,
    target::URI_LIST,
    target::GNOME_COPIED_FILES,
    target::KDE_CUT_SELECTION,
    target::KDE_PASSWORD_HINT,
];

impl Worker {
    /// Connects and prepares everything, without starting a thread. Returns the worker, the
    /// sender of its commands and the receiver of its change notices.
    fn connect(display: Option<&str>) -> Result<(Self, Sender<Command>, Receiver<()>)> {
        let (conn, screen) = x11rb::connect(display).context("connect to the X server")?;
        let root = conn.setup().roots.get(screen).ok_or_else(|| anyhow!("no such screen"))?.root;
        conn.xfixes_query_version(5, 0)?.reply().context("the XFIXES extension is required")?;

        let window = conn.generate_id()?;
        let aux = xproto::CreateWindowAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE);
        conn.create_window(0, window, root, -1, -1, 1, 1, 0, xproto::WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT, &aux)?
            .check()
            .context("create the clipboard window")?;
        let intern = |name: &str| -> Result<Atom> { Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom) };
        let clipboard = intern("CLIPBOARD")?;
        let incr = intern("INCR")?;
        let transfer = intern("_SEAM_CLIPBOARD")?;
        let wake = intern("_SEAM_WAKE")?;
        let mut names = HashMap::new();
        for name in KNOWN_TARGETS {
            names.insert(name, intern(name)?);
        }
        let mask = xfixes::SelectionEventMask::SET_SELECTION_OWNER
            | xfixes::SelectionEventMask::SELECTION_WINDOW_DESTROY
            | xfixes::SelectionEventMask::SELECTION_CLIENT_CLOSE;
        conn.xfixes_select_selection_input(window, clipboard, mask)?.check()?;
        conn.flush()?;

        let shared = Arc::new(Shared { conn, window, wake, stop: AtomicBool::new(false), watcher: Mutex::new(None) });
        let (command_tx, command_rx) = mpsc::channel();
        let (change_tx, change_rx) = mpsc::channel::<()>();
        let worker = Worker {
            shared,
            commands: command_rx,
            changes: change_tx,
            clipboard,
            incr,
            targets: names[target::TARGETS],
            timestamp: names[target::TIMESTAMP],
            transfer,
            names,
            owned: None,
            owner_changes: 0,
            owned_since: x11rb::CURRENT_TIME,
            outgoing: Vec::new(),
        };
        Ok((worker, command_tx, change_rx))
    }
}

impl X11Clipboard {
    /// `display` names an X server other than the session's (tests).
    pub fn new(display: Option<&str>) -> Result<Self> {
        let (mut worker, command_tx, change_rx) = Worker::connect(display)?;
        let shared = worker.shared.clone();

        // The callback runs on its own thread: it may read the clipboard, which waits for the
        // thread below.
        let notify = shared.clone();
        std::thread::Builder::new().name("seam-x11-clipboard-notify".into()).spawn(move || {
            while change_rx.recv().is_ok() {
                let callback = notify.watcher.lock().unwrap_or_else(|e| e.into_inner()).clone();
                if let Some(callback) = callback {
                    callback();
                }
            }
        })?;

        let thread = std::thread::Builder::new()
            .name("seam-x11-clipboard".into())
            .spawn(move || worker.run())
            .context("start the clipboard thread")?;
        Ok(Self { shared, commands: Mutex::new(command_tx), thread: Some(thread) })
    }

    fn ask<T>(&self, make: impl FnOnce(Sender<Result<T>>) -> Command) -> Result<T> {
        let (tx, rx) = mpsc::channel();
        self.commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(make(tx))
            .map_err(|_| anyhow!("the clipboard thread has stopped"))?;
        self.shared.wake();
        rx.recv_timeout(Duration::from_secs(30)).map_err(|_| anyhow!("the clipboard thread did not answer"))?
    }
}

impl ClipboardBackend for X11Clipboard {
    fn read_marked(&self) -> Result<Option<MarkedContent>> {
        self.ask(Command::Read)
    }

    fn write(&self, content: &ClipboardContent) -> Result<()> {
        self.ask(|tx| Command::Write(Box::new(content.clone()), tx))
    }

    fn start_watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<()> {
        *self.shared.watcher.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::from(on_change));
        Ok(())
    }

    fn stop_watch(&self) {
        *self.shared.watcher.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl Drop for X11Clipboard {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Worker {
    fn conn(&self) -> &RustConnection {
        &self.shared.conn
    }

    fn atom(&self, name: &'static str) -> Atom {
        self.names[name]
    }

    fn run(&mut self) {
        while let Ok(event) = self.shared.conn.wait_for_event() {
            self.handle(event);
            if self.shared.stop.load(Ordering::Acquire) {
                break;
            }
            while let Ok(command) = self.commands.try_recv() {
                match command {
                    Command::Read(reply) => {
                        let _ = reply.send(self.read_marked());
                    }
                    Command::Write(content, reply) => {
                        let _ = reply.send(self.write(*content));
                    }
                }
            }
            let _ = self.shared.conn.flush();
        }
        // Closing the connection gives the selection up; pasting programs see an empty clipboard.
    }

    /// Everything that can arrive at any time. Commands are not run from here, so a read that is
    /// waiting for an answer can pass other events through without starting another read.
    fn handle(&mut self, event: Event) {
        match event {
            Event::XfixesSelectionNotify(e) if e.selection == self.clipboard => {
                self.owner_changes += 1;
                if e.owner == self.shared.window {
                    self.owned_since = e.selection_timestamp;
                } else if self.lost_ownership() {
                    let _ = self.changes.send(());
                }
            }
            Event::SelectionClear(e) if e.selection == self.clipboard => {
                self.lost_ownership();
            }
            Event::SelectionRequest(e) => self.answer(&e),
            Event::PropertyNotify(e) if e.state == xproto::Property::DELETE => self.continue_outgoing(e.window, e.atom),
            _ => {}
        }
    }

    // --- Seam owns the clipboard -------------------------------------------------------------

    /// A notice says another program took the clipboard. It may be an old one: the other
    /// program took it, then Seam took it back, and only now the first notice is read. Forgetting
    /// Seam's content then would leave Seam the owner of a clipboard it answers nothing for, so
    /// the server is asked who owns it now. Returns whether Seam really is no longer the owner.
    fn lost_ownership(&mut self) -> bool {
        let owner = self
            .conn()
            .get_selection_owner(self.clipboard)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.owner);
        if self.owned.is_some() && owner == Some(self.shared.window) {
            return false;
        }
        self.owned = None;
        true
    }

    fn build(&self, content: ClipboardContent) -> Owned {
        let mut data: Vec<(Atom, Atom, Arc<Vec<u8>>)> = Vec::new();
        let utf8 = self.atom(target::UTF8_STRING);
        let mut add = |name: &'static str, kind: Option<Atom>, bytes: &Arc<Vec<u8>>| {
            let atom = self.atom(name);
            data.push((atom, kind.unwrap_or(atom), bytes.clone()));
        };
        let mut add_text = |text: &str| {
            let bytes = Arc::new(text.as_bytes().to_vec());
            add(target::UTF8_STRING, None, &bytes);
            add(target::TEXT_PLAIN_UTF8, None, &bytes);
            add(target::TEXT_PLAIN, None, &bytes);
            add(target::TEXT, Some(utf8), &bytes);
            add(target::STRING, None, &Arc::new(encode_latin1(text)));
        };
        match &content {
            ClipboardContent::Text { plain, html } => {
                add_text(plain);
                if let Some(html) = html {
                    add(target::TEXT_HTML, None, &Arc::new(html.as_bytes().to_vec()));
                }
            }
            ClipboardContent::Image { png } => add(target::IMAGE_PNG, None, &Arc::new(png.clone())),
            ClipboardContent::Files { paths } => {
                add_text(&String::from_utf8_lossy(&format_paths_as_text(paths)));
                add(target::URI_LIST, None, &Arc::new(format_uri_list(paths)));
                add(target::GNOME_COPIED_FILES, None, &Arc::new(format_gnome_copied_files(paths)));
            }
        }
        Owned { content, data }
    }

    fn write(&mut self, content: ClipboardContent) -> Result<()> {
        if content.inline_len() > MAX_INLINE_CLIPBOARD_BYTES {
            bail!("clipboard content is larger than the limit");
        }
        self.owned = Some(self.build(content));
        self.conn().set_selection_owner(self.shared.window, self.clipboard, x11rb::CURRENT_TIME)?;
        let owner = self.conn().get_selection_owner(self.clipboard)?.reply()?.owner;
        if owner != self.shared.window {
            self.owned = None;
            bail!("the X server did not give Seam the clipboard");
        }
        Ok(())
    }

    fn answer(&mut self, request: &xproto::SelectionRequestEvent) {
        // A very old client leaves the property empty and means the target's own name.
        let property = if request.property == x11rb::NONE { request.target } else { request.property };
        let served = self.serve(request, property).unwrap_or(false);
        let notify = xproto::SelectionNotifyEvent {
            response_type: xproto::SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if served { property } else { x11rb::NONE },
        };
        let _ = self.conn().send_event(false, request.requestor, xproto::EventMask::NO_EVENT, notify);
        let _ = self.conn().flush();
    }

    fn serve(&mut self, request: &xproto::SelectionRequestEvent, property: Atom) -> Result<bool> {
        if request.selection != self.clipboard {
            return Ok(false);
        }
        let Some(owned) = &self.owned else { return Ok(false) };
        let replace = xproto::PropMode::REPLACE;
        if request.target == self.targets {
            let mut list = vec![self.targets, self.timestamp];
            list.extend(owned.data.iter().map(|(atom, _, _)| *atom));
            self.conn().change_property32(replace, request.requestor, property, xproto::AtomEnum::ATOM, &list)?;
            return Ok(true);
        }
        if request.target == self.timestamp {
            // When Seam took the clipboard, in the server's time; a program compares it with the
            // time of its own request.
            self.conn().change_property32(replace, request.requestor, property, xproto::AtomEnum::INTEGER, &[self.owned_since])?;
            return Ok(true);
        }
        let Some((_, kind, data)) = owned.data.iter().find(|(atom, _, _)| *atom == request.target).cloned() else {
            return Ok(false);
        };
        if data.len() <= INCR_THRESHOLD {
            self.conn().change_property8(replace, request.requestor, property, kind, &data)?;
            return Ok(true);
        }
        // In pieces: say how much is coming, then one piece each time the requestor has taken
        // the previous one (it deletes the property).
        let now = Instant::now();
        self.outgoing.retain(|o| now.duration_since(o.touched) < OUTGOING_TIMEOUT);
        self.outgoing.retain(|o| !(o.requestor == request.requestor && o.property == property));
        let aux = xproto::ChangeWindowAttributesAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE);
        self.conn().change_window_attributes(request.requestor, &aux)?;
        self.conn().change_property32(replace, request.requestor, property, self.incr, &[data.len() as u32])?;
        self.outgoing.push(Outgoing { requestor: request.requestor, property, kind, data, offset: 0, touched: now });
        self.trim_outgoing();
        Ok(true)
    }

    /// Keep the long answers under way within [`OUTGOING_MOST`] and [`OUTGOING_MOST_BYTES`]: drop
    /// the ones idle longest, never the newest.
    fn trim_outgoing(&mut self) {
        loop {
            let bytes: usize = self.outgoing.iter().map(|o| o.data.len()).sum();
            if self.outgoing.len() <= 1 || (self.outgoing.len() <= OUTGOING_MOST && bytes <= OUTGOING_MOST_BYTES) {
                return;
            }
            let newest = self.outgoing.len() - 1;
            let idle_longest = self.outgoing[..newest]
                .iter()
                .enumerate()
                .min_by_key(|(_, o)| o.touched)
                .map_or(0, |(index, _)| index);
            self.outgoing.remove(idle_longest);
        }
    }

    fn continue_outgoing(&mut self, window: Window, property: Atom) {
        let Some(index) = self.outgoing.iter().position(|o| o.requestor == window && o.property == property) else {
            return;
        };
        let transfer = &mut self.outgoing[index];
        let end = (transfer.offset + INCR_CHUNK).min(transfer.data.len());
        let piece = &transfer.data[transfer.offset..end];
        let finished = piece.is_empty();
        let sent = self
            .shared
            .conn
            .change_property8(xproto::PropMode::REPLACE, window, property, transfer.kind, piece)
            .is_ok();
        transfer.offset = end;
        transfer.touched = Instant::now();
        // The empty piece is the end of the transfer.
        if finished || !sent {
            self.outgoing.remove(index);
        }
        let _ = self.shared.conn.flush();
    }

    // --- Another program owns the clipboard --------------------------------------------------

    /// The next event before `deadline`, passing everything else through [`Self::handle`].
    fn wait_for(&mut self, deadline: Instant, mut wanted: impl FnMut(&Event) -> bool) -> Result<Option<Event>> {
        loop {
            match self.shared.conn.poll_for_event()? {
                Some(event) if wanted(&event) => return Ok(Some(event)),
                Some(event) => self.handle(event),
                None if Instant::now() >= deadline => return Ok(None),
                None => std::thread::sleep(Duration::from_micros(300)),
            }
        }
    }

    /// Ask the owner for one target. `None` when it refuses or does not answer.
    fn fetch(&mut self, target_atom: Atom) -> Result<Option<Vec<u8>>> {
        let window = self.shared.window;
        let (clipboard, transfer, incr) = (self.clipboard, self.transfer, self.incr);
        self.conn().delete_property(window, transfer)?;
        self.conn().convert_selection(window, clipboard, target_atom, transfer, x11rb::CURRENT_TIME)?;
        self.conn().flush()?;
        let answered = self.wait_for(Instant::now() + ANSWER_TIMEOUT, |event| {
            matches!(event, Event::SelectionNotify(e) if e.requestor == window && e.selection == clipboard && e.target == target_atom)
        })?;
        let Some(Event::SelectionNotify(notify)) = answered else { return Ok(None) };
        if notify.property == x11rb::NONE {
            return Ok(None);
        }
        let max_words = (MAX_INLINE_CLIPBOARD_BYTES / 4 + 1) as u32;
        let first = self.conn().get_property(true, window, transfer, xproto::AtomEnum::ANY, 0, max_words)?.reply()?;
        if first.type_ != incr {
            if first.bytes_after > 0 || first.value.len() > MAX_INLINE_CLIPBOARD_BYTES {
                let _ = self.conn().delete_property(window, transfer);
                let _ = self.conn().flush();
                bail!("clipboard content is larger than the limit");
            }
            return Ok(Some(first.value));
        }
        // In pieces: each arrives as a new value of the property; an empty one ends it.
        self.conn().flush()?;
        let mut data = Vec::new();
        loop {
            let piece = self.wait_for(Instant::now() + ANSWER_TIMEOUT, |event| {
                matches!(event, Event::PropertyNotify(e)
                    if e.window == window && e.atom == transfer && e.state == xproto::Property::NEW_VALUE)
            })?;
            if piece.is_none() {
                return Ok(None);
            }
            let reply = self.conn().get_property(true, window, transfer, xproto::AtomEnum::ANY, 0, max_words)?.reply()?;
            self.conn().flush()?;
            if reply.bytes_after > 0 || data.len().saturating_add(reply.value.len()) > MAX_INLINE_CLIPBOARD_BYTES {
                let _ = self.conn().delete_property(window, transfer);
                let _ = self.conn().flush();
                bail!("clipboard content is larger than the limit");
            }
            if reply.value.is_empty() {
                return Ok(Some(data));
            }
            data.extend_from_slice(&reply.value);
        }
    }

    fn offered_targets(&mut self) -> Result<Vec<&'static str>> {
        let Some(raw) = self.fetch(self.targets)? else { return Ok(Vec::new()) };
        let atoms: Vec<Atom> = raw.as_chunks::<4>().0.iter().map(|&b| u32::from_ne_bytes(b)).collect();
        Ok(KNOWN_TARGETS.into_iter().filter(|name| atoms.contains(&self.names[name])).collect())
    }

    /// The content and its mark. Mark and content are separate questions to the owner, so a
    /// change of owner in between means asking again; a clipboard that will not hold still counts
    /// as private.
    fn read_marked(&mut self) -> Result<Option<MarkedContent>> {
        let mut last = None;
        for _ in 0..3 {
            self.take_waiting_events()?;
            let before = self.owner_changes;
            let (content, private) = self.read_once()?;
            self.take_waiting_events()?;
            let settled = self.owner_changes == before;
            last = content.map(|content| MarkedContent { content, private: private || !settled });
            if settled {
                break;
            }
        }
        Ok(last)
    }

    /// Everything the server has said up to now.
    fn take_waiting_events(&mut self) -> Result<()> {
        // The answer comes after every event the server sent before it.
        self.conn().get_input_focus()?.reply()?;
        while let Some(event) = self.shared.conn.poll_for_event()? {
            self.handle(event);
        }
        Ok(())
    }

    fn read_once(&mut self) -> Result<(Option<ClipboardContent>, bool)> {
        if let Some(owned) = &self.owned {
            return Ok((Some(owned.content.clone()), false));
        }
        if self.conn().get_selection_owner(self.clipboard)?.reply()?.owner == x11rb::NONE {
            return Ok((None, false));
        }
        let offered = self.offered_targets()?;
        let content = self.read_offered(&offered)?;
        let private = content.is_some() && offered.contains(&target::KDE_PASSWORD_HINT) && {
            let hint = self.fetch(self.atom(target::KDE_PASSWORD_HINT)).unwrap_or(None);
            marks::kde_hint_is_secret(hint.as_deref())
        };
        Ok((content, private))
    }

    fn read_offered(&mut self, offered: &[&'static str]) -> Result<Option<ClipboardContent>> {
        let mut plan = plan_read(offered);
        loop {
            match plan.take() {
                None => return Ok(None),
                Some(ReadPlan::Files { target: name }) => {
                    let paths = match self.fetch(self.atom(name))? {
                        Some(bytes) if name == target::GNOME_COPIED_FILES => parse_gnome_copied_files(&bytes),
                        Some(bytes) => parse_uri_list(&bytes),
                        None => Vec::new(),
                    };
                    if !paths.is_empty() {
                        return Ok(Some(ClipboardContent::Files { paths }));
                    }
                    // A link, or a list of things that are not local files.
                    plan = plan_read_without_files(offered);
                }
                Some(ReadPlan::Image) => {
                    return Ok(match self.fetch(self.atom(target::IMAGE_PNG))? {
                        Some(png) if validate_png_bytes(&png).is_ok() => Some(ClipboardContent::Image { png }),
                        _ => None,
                    });
                }
                Some(ReadPlan::Text { target: name, html }) => {
                    let Some(bytes) = self.fetch(self.atom(name))? else { return Ok(None) };
                    let plain = decode_text(name, &bytes);
                    let html = if html {
                        self.fetch(self.atom(target::TEXT_HTML))?.map(|b| decode_html(&b)).filter(|h| !h.is_empty())
                    } else {
                        None
                    };
                    if plain.is_empty() && html.is_none() {
                        return Ok(None);
                    }
                    return Ok(Some(ClipboardContent::Text { plain, html }));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
