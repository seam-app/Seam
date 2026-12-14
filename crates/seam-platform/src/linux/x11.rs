//! The X11 session backend: everything goes through the X server, with no extra privileges.
//!
//! - **Monitors**: RandR monitors, one scale for the desktop from `Xft.dpi`.
//! - **Capture**: XInput2 raw events on the root window while this computer has its own pointer;
//!   an active pointer and keyboard grab with an invisible cursor while another computer has it.
//! - **Injection**: the XTEST extension.
//!
//! What the X server does for us when Seam dies: it ends every grab of a client whose connection
//! closes and gives the pointer its normal cursor back, so a crash or a kill cannot hold the
//! keyboard or the mouse. Keys and buttons pressed through XTEST are not let go by the server.
//! [`X11Inject`] lets go of them on a normal exit, the release watchdog
//! ([`super::watchdog`]) when Seam ends in any other way, and [`heal`] at the next start if both
//! were killed together.
//!
//! Seam's own injected events come from the server's XTEST devices, and capture ignores those
//! devices. Another program that injects through XTEST is ignored with them.
//!
//! Which events capture gets: the server gives each event of a real device to this client once.
//! While Seam holds the grab it arrives as a core event of the grab, and the raw copy is withheld
//! from the grabbing client; at any other time it arrives as a raw event. So both kinds are
//! always handled and neither is filtered by what Seam believes the grab state to be: a belief
//! that is a moment behind the server would drop the events around a crossing.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use seam_proto::keymap;
use seam_proto::{Button, DisplayInfo, MomentumPhase, PointerDevice, ScrollEvent, ScrollPhase};
use x11rb::connection::Connection;
use x11rb::protocol::randr::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xkb::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::logic::{
    absolute_device_delta, button_to_x, desktop_bounds, display_rects, monitors_to_displays, parse_xft_dpi,
    raw_xy, scale_from_dpi, well_inside_a_display, x_button, GrabMotion, KeyTracker, MonitorPx, WheelSteps, XButton,
};
use super::session_watch::SessionWatch;
use super::watchdog::Watchdog;
use crate::macos::logic::{
    display_local_to_global, global_to_display_local, step_logical_cursor_checked, DisplayRect,
};
use crate::{Capture, CapturedEvent, Displays, EnvironmentSink, Inject, MoveOutcome};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn connect(display: Option<&str>) -> Result<(RustConnection, xproto::Window, usize)> {
    let (conn, screen) = x11rb::connect(display).context("connect to the X server")?;
    let root = conn
        .setup()
        .roots
        .get(screen)
        .ok_or_else(|| anyhow!("the X server has no screen {screen}"))?
        .root;
    Ok((conn, root, screen))
}

// ---------------------------------------------------------------------------
// The desktop: monitors and scale, shared by the three parts
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
struct DesktopState {
    displays: Vec<DisplayInfo>,
    rects: Vec<DisplayRect>,
    scale: f64,
}

/// The monitor layout as last read, kept current by the watcher thread of [`X11Displays`], and
/// what capture and injection tell each other about the pointer.
pub(crate) struct Desktop {
    state: Mutex<Arc<DesktopState>>,
    /// Movements of this computer's own pointing devices seen by capture. The injector compares
    /// it to know that the pointer is no longer where it put it, without asking the server.
    local_motion: AtomicU64,
    /// Placements of the pointer by the injector. Capture compares it for the same reason.
    placements: AtomicU64,
    /// Questions to the server about where the pointer is: each is a round trip.
    pointer_queries: AtomicU64,
}

impl Desktop {
    fn new(first: DesktopState) -> Self {
        Self {
            state: Mutex::new(Arc::new(first)),
            local_motion: AtomicU64::new(0),
            placements: AtomicU64::new(0),
            pointer_queries: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> Arc<DesktopState> {
        lock(&self.state).clone()
    }

    fn scale(&self) -> f64 {
        lock(&self.state).scale
    }
}

/// An invisible window of this client, to wake a thread that waits for events of `conn`.
fn wake_window(conn: &RustConnection, root: xproto::Window) -> Result<(xproto::Window, xproto::Atom)> {
    let window = conn.generate_id()?;
    let _ = conn.create_window(
        0,
        window,
        root,
        -1,
        -1,
        1,
        1,
        0,
        xproto::WindowClass::INPUT_ONLY,
        x11rb::COPY_FROM_PARENT,
        &xproto::CreateWindowAux::new(),
    )?;
    let atom = conn.intern_atom(false, b"_SEAM_WAKE")?.reply()?.atom;
    Ok((window, atom))
}

fn send_wake(conn: &RustConnection, window: xproto::Window, atom: xproto::Atom) {
    let event = xproto::ClientMessageEvent::new(32, window, atom, [0u32; 5]);
    let _ = conn.send_event(false, window, xproto::EventMask::NO_EVENT, event);
    let _ = conn.flush();
}

fn read_desktop(conn: &RustConnection, root: xproto::Window, screen: usize) -> Result<DesktopState> {
    let resources = conn
        .get_property(false, root, xproto::AtomEnum::RESOURCE_MANAGER, xproto::AtomEnum::STRING, 0, 1 << 18)?
        .reply()
        .map(|reply| String::from_utf8_lossy(&reply.value).into_owned())
        .unwrap_or_default();
    let scale = scale_from_dpi(parse_xft_dpi(&resources));

    let mut monitors = Vec::new();
    if let Ok(reply) = conn.randr_get_monitors(root, true)?.reply() {
        for monitor in reply.monitors {
            let name = conn
                .get_atom_name(monitor.name)?
                .reply()
                .map(|reply| String::from_utf8_lossy(&reply.name).into_owned())
                .unwrap_or_default();
            monitors.push(MonitorPx {
                name,
                x: i32::from(monitor.x),
                y: i32::from(monitor.y),
                width: u32::from(monitor.width),
                height: u32::from(monitor.height),
                primary: monitor.primary,
            });
        }
    }
    if monitors.is_empty() {
        // No RandR 1.5: the whole screen is one display.
        let setup = conn.setup();
        let screen = &setup.roots[screen];
        monitors.push(MonitorPx {
            name: "screen".into(),
            x: 0,
            y: 0,
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
            primary: true,
        });
    }
    let displays = monitors_to_displays(&monitors, scale);
    let rects = display_rects(&displays);
    Ok(DesktopState { displays, rects, scale })
}

type DisplayCallback = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

/// The watcher thread's connection, shared so that dropping [`X11Displays`] can wake it.
struct DisplayWatch {
    conn: RustConnection,
    wake_window: xproto::Window,
    wake_atom: xproto::Atom,
    stop: AtomicBool,
}

pub struct X11Displays {
    desktop: Arc<Desktop>,
    callback: DisplayCallback,
    watch: Arc<DisplayWatch>,
    thread: Option<JoinHandle<()>>,
    /// Sleep, lock and session switch, once the engine has asked for them.
    session: Mutex<Option<SessionWatch>>,
}

impl X11Displays {
    /// Reads the layout once and starts the thread that keeps it current. The thread ends when
    /// this is dropped, or by itself when the X server goes away.
    pub(crate) fn new(display: Option<&str>) -> Result<(Self, Arc<Desktop>)> {
        let (conn, root, screen) = connect(display)?;
        let _ = conn.randr_query_version(1, 5)?.reply();
        let first = read_desktop(&conn, root, screen)?;
        let desktop = Arc::new(Desktop::new(first));
        let callback: DisplayCallback = Arc::new(Mutex::new(None));
        let (wake_window, wake_atom) = wake_window(&conn, root)?;

        let mask = randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE | randr::NotifyMask::OUTPUT_CHANGE;
        let _ = conn.randr_select_input(root, mask)?;
        // The scale lives in a root window property.
        let aux = xproto::ChangeWindowAttributesAux::new().event_mask(xproto::EventMask::PROPERTY_CHANGE);
        let _ = conn.change_window_attributes(root, &aux)?;
        conn.flush()?;

        let watch = Arc::new(DisplayWatch { conn, wake_window, wake_atom, stop: AtomicBool::new(false) });
        let watching = watch.clone();
        let shared = desktop.clone();
        let notify = callback.clone();
        let thread = std::thread::Builder::new()
            .name("seam-x11-displays".into())
            .spawn(move || {
                let conn = &watching.conn;
                while let Ok(event) = conn.wait_for_event() {
                    if watching.stop.load(Ordering::Acquire) {
                        break;
                    }
                    let relevant = match event {
                        Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) | Event::ConfigureNotify(_) => true,
                        Event::PropertyNotify(e) => e.atom == u32::from(xproto::AtomEnum::RESOURCE_MANAGER),
                        _ => false,
                    };
                    if !relevant {
                        continue;
                    }
                    let Ok(next) = read_desktop(conn, root, screen) else { break };
                    let changed = {
                        let mut state = lock(&shared.state);
                        let changed = **state != next;
                        *state = Arc::new(next);
                        changed
                    };
                    if changed {
                        if let Some(cb) = lock(&notify).as_ref() {
                            cb();
                        }
                    }
                }
            })
            .context("start the display watcher")?;

        let displays =
            Self { desktop: desktop.clone(), callback, watch, thread: Some(thread), session: Mutex::new(None) };
        Ok((displays, desktop))
    }
}

impl Drop for X11Displays {
    fn drop(&mut self) {
        self.watch.stop.store(true, Ordering::Release);
        send_wake(&self.watch.conn, self.watch.wake_window, self.watch.wake_atom);
        if let Some(thread) = self.thread.take() {
            // The callback runs on the watcher thread; if it is what drops this, do not wait for
            // the thread from inside itself.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

impl Displays for X11Displays {
    fn list(&self) -> Vec<DisplayInfo> {
        self.desktop.snapshot().displays.clone()
    }

    fn watch(&self, cb: Box<dyn Fn() + Send>) {
        *lock(&self.callback) = Some(cb);
    }

    fn watch_with_environment(&self, cb: Box<dyn Fn() + Send>, sink: EnvironmentSink) {
        self.watch(cb);
        *lock(&self.session) = SessionWatch::start(sink);
    }
}

// ---------------------------------------------------------------------------
// Capture
// ---------------------------------------------------------------------------

/// How long `set_grab(true)` keeps asking when another program holds the pointer or the keyboard
/// (an open menu, a drag, a screen locker): a few tries a few milliseconds apart. After that the
/// crossing is called off, see [`CaptureShared::grab_refused`].
const GRAB_ATTEMPTS: u32 = 5;
const GRAB_RETRY: Duration = Duration::from_millis(4);

#[derive(Debug, Clone, Copy, Default)]
struct DeviceKind {
    /// One of the server's XTEST devices: injected input, Seam's own included.
    xtest: bool,
    /// Reports positions, not movement.
    absolute: bool,
}

struct CaptureShared {
    conn: RustConnection,
    root: xproto::Window,
    wake_window: xproto::Window,
    wake_atom: xproto::Atom,
    blank_cursor: xproto::Cursor,
    desktop: Arc<Desktop>,
    running: AtomicBool,
    stop: AtomicBool,
    /// A grab was asked for and the server refused it: the capture thread reports it.
    grab_refused: AtomicBool,
    /// Seam holds the grab. Read on the capture thread, so not behind a lock.
    grab_active: AtomicBool,
    /// Serialises taking the grab and giving it back. `set_grab(true)` may wait a few
    /// milliseconds with it held; the capture thread takes it only to let go.
    transition: Mutex<()>,
    /// The movement bookkeeping of the current grab.
    motion: Mutex<Option<GrabMotion>>,
}

impl CaptureShared {
    fn wake(&self) {
        send_wake(&self.conn, self.wake_window, self.wake_atom);
    }

    /// Centre of the primary display in pixels: where the hidden pointer waits.
    fn park_point(&self) -> ((i32, i32), i32) {
        let desktop = self.desktop.snapshot();
        let rect = desktop
            .rects
            .iter()
            .find(|d| d.primary)
            .or(desktop.rects.first())
            .copied()
            .unwrap_or(DisplayRect { id: 0, x: 0.0, y: 0.0, w: 640.0, h: 480.0, primary: true });
        let park = (
            ((rect.x + rect.w / 2.0) * desktop.scale).round() as i32,
            ((rect.y + rect.h / 2.0) * desktop.scale).round() as i32,
        );
        let stray = ((rect.w.min(rect.h) * desktop.scale) / 4.0).round() as i32;
        (park, stray.max(16))
    }

    /// One try to take the pointer and the keyboard. `Some` is where the pointer was at that
    /// moment. The pointer is asked first, so a program that holds it (a menu, a drag) never
    /// sees its keyboard focus taken away for an instant.
    fn try_grab_once(&self) -> Result<Option<(i32, i32)>> {
        let mask = xproto::EventMask::POINTER_MOTION | xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE;
        let pointer = self
            .conn
            .grab_pointer(
                false,
                self.root,
                mask,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                self.blank_cursor,
                x11rb::CURRENT_TIME,
            )?
            .reply()?;
        if pointer.status != xproto::GrabStatus::SUCCESS {
            return Ok(None);
        }
        // The keyboard and the pointer's place in one round trip: until the warp that follows,
        // the held pointer can still run into a screen edge and lose movement there.
        let keyboard = self.conn.grab_keyboard(
            false,
            self.root,
            x11rb::CURRENT_TIME,
            xproto::GrabMode::ASYNC,
            xproto::GrabMode::ASYNC,
        )?;
        let at = self.conn.query_pointer(self.root)?;
        let keyboard = keyboard.reply()?;
        let at = at.reply()?;
        if keyboard.status != xproto::GrabStatus::SUCCESS {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
            self.conn.flush()?;
            return Ok(None);
        }
        Ok(Some((i32::from(at.root_x), i32::from(at.root_y))))
    }

    /// Give the grab back. The caller holds [`Self::transition`].
    fn release(&self, _transition: &MutexGuard<'_, ()>) {
        if self.grab_active.swap(false, Ordering::AcqRel) {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            let _ = self.conn.flush();
        }
        *lock(&self.motion) = None;
    }

    fn set_grab(&self, grab: bool) {
        let transition = lock(&self.transition);
        if !grab {
            self.release(&transition);
            return;
        }
        if self.grab_active.load(Ordering::Acquire) || !self.running.load(Ordering::Acquire) {
            return;
        }
        let mut granted = false;
        for attempt in 0..GRAB_ATTEMPTS {
            // Held from before the request until the bookkeeping exists: the first motion event
            // of the grab can reach the capture thread before this thread has the reply.
            let mut motion = lock(&self.motion);
            match self.try_grab_once() {
                Ok(Some(at)) => {
                    let (park, stray) = self.park_point();
                    let mut tracking = GrabMotion::new(park, at, stray);
                    // A warp to where the pointer already is moves nothing, and a server need not
                    // report it: there would be no event to tell from real movement.
                    if at != park {
                        if let Some(sequence) = self.warp_to(park) {
                            tracking.note_warp(sequence);
                        }
                    }
                    *motion = Some(tracking);
                    self.grab_active.store(true, Ordering::Release);
                    granted = true;
                    break;
                }
                Ok(None) if attempt + 1 < GRAB_ATTEMPTS => {
                    drop(motion);
                    std::thread::sleep(GRAB_RETRY);
                }
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if !granted {
            // Another program holds the pointer or the keyboard. Forwarding input that the local
            // desktop also receives would be worse than not crossing, so the crossing is called
            // off: the capture thread tells the engine with `EmergencyRelease`.
            // Half a grab must not stay behind when the second request failed with an error.
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            let _ = self.conn.flush();
            tracing::warn!("the X server refused the input grab; the cursor stays on this computer");
            self.grab_refused.store(true, Ordering::Release);
            self.wake();
        }
    }

    /// Warp the pointer and return the number of the request, for [`GrabMotion::note_warp`].
    fn warp_to(&self, point: (i32, i32)) -> Option<u16> {
        let cookie = self
            .conn
            .warp_pointer(x11rb::NONE, self.root, 0, 0, 0, 0, point.0 as i16, point.1 as i16)
            .ok()?;
        let sequence = cookie.sequence_number() as u16;
        drop(cookie);
        let _ = self.conn.flush();
        Some(sequence)
    }
}

pub struct X11Capture {
    display: Option<String>,
    desktop: Arc<Desktop>,
    ignore_xtest: bool,
    shared: Option<Arc<CaptureShared>>,
    thread: Option<JoinHandle<()>>,
}

impl X11Capture {
    pub(crate) fn new(display: Option<&str>, desktop: Arc<Desktop>) -> Self {
        Self { display: display.map(str::to_owned), desktop, ignore_xtest: true, shared: None, thread: None }
    }

    /// Tests have no physical device: they drive capture with XTEST events.
    #[cfg(test)]
    fn accept_xtest(mut self) -> Self {
        self.ignore_xtest = false;
        self
    }

    fn open(&self) -> Result<Arc<CaptureShared>> {
        let (conn, root, _) = connect(self.display.as_deref())?;
        let version = conn.xinput_xi_query_version(2, 2)?.reply().context("XInput2 is required")?;
        if (version.major_version, version.minor_version) < (2, 1) {
            return Err(anyhow!("XInput 2.1 or newer is required"));
        }
        // With detectable auto-repeat a held key repeats as presses only, not release and press.
        if conn.xkb_use_extension(1, 0)?.reply().is_ok() {
            let flag = xkb::PerClientFlag::DETECTABLE_AUTO_REPEAT;
            let none = xkb::BoolCtrl::from(0u32);
            let _ = conn.xkb_per_client_flags(0x100, flag, flag, none, none, none)?.reply();
        }

        let (wake_window, wake_atom) = wake_window(&conn, root)?;

        // An empty one-pixel cursor: the pointer is invisible for as long as the grab lasts.
        let pixmap = conn.generate_id()?;
        let gc = conn.generate_id()?;
        let blank_cursor = conn.generate_id()?;
        let _ = conn.create_pixmap(1, pixmap, root, 1, 1)?;
        let _ = conn.create_gc(gc, pixmap, &xproto::CreateGCAux::new().foreground(0))?;
        let _ = conn.poly_fill_rectangle(pixmap, gc, &[xproto::Rectangle { x: 0, y: 0, width: 1, height: 1 }])?;
        let _ = conn.create_cursor(blank_cursor, pixmap, pixmap, 0, 0, 0, 0, 0, 0, 0, 0)?;
        let _ = conn.free_gc(gc)?;
        let _ = conn.free_pixmap(pixmap)?;

        let raw = xinput::XIEventMask::RAW_MOTION
            | xinput::XIEventMask::RAW_KEY_PRESS
            | xinput::XIEventMask::RAW_KEY_RELEASE
            | xinput::XIEventMask::RAW_BUTTON_PRESS
            | xinput::XIEventMask::RAW_BUTTON_RELEASE;
        let masks = [
            xinput::EventMask { deviceid: xinput::Device::ALL_MASTER.into(), mask: vec![raw] },
            xinput::EventMask { deviceid: xinput::Device::ALL.into(), mask: vec![xinput::XIEventMask::HIERARCHY] },
        ];
        conn.xinput_xi_select_events(root, &masks)?.check().context("select raw input events")?;
        conn.flush()?;

        Ok(Arc::new(CaptureShared {
            conn,
            root,
            wake_window,
            wake_atom,
            blank_cursor,
            desktop: self.desktop.clone(),
            running: AtomicBool::new(true),
            stop: AtomicBool::new(false),
            grab_refused: AtomicBool::new(false),
            grab_active: AtomicBool::new(false),
            transition: Mutex::new(()),
            motion: Mutex::new(None),
        }))
    }
}

fn read_devices(conn: &RustConnection) -> HashMap<u16, DeviceKind> {
    let mut devices = HashMap::new();
    let Some(reply) = conn.xinput_xi_query_device(xinput::Device::ALL).ok().and_then(|c| c.reply().ok()) else {
        return devices;
    };
    for info in reply.infos {
        let absolute = info.classes.iter().any(|class| match &class.data {
            xinput::DeviceClassData::Valuator(v) => v.number < 2 && v.mode == xinput::ValuatorMode::ABSOLUTE,
            _ => false,
        });
        let xtest = info.name.starts_with(b"Virtual core XTEST");
        devices.insert(info.deviceid, DeviceKind { xtest, absolute });
    }
    devices
}

fn wheel_event(dx: f32, dy: f32) -> CapturedEvent {
    CapturedEvent::Scroll(ScrollEvent {
        dx,
        dy,
        precise: false,
        device: PointerDevice::Mouse,
        phase: ScrollPhase::None,
        momentum: MomentumPhase::None,
    })
}

/// How long a pointer position worked out from movement is believed before the server is asked
/// again. Asking is a round trip (about 50 microseconds against a local server, measured on the
/// test runner); at a thousand events a second that was most of the cost of each event.
const POINTER_TRUST: Duration = Duration::from_millis(20);
/// How near to an edge of its display the pointer may come and still be worked out. Nearer than
/// this the server is asked for every event, because the edge is where a crossing is decided.
const POINTER_EDGE_MARGIN: f64 = 24.0;

/// Where the pointer is, in pixels, as far as capture knows without asking.
struct PointerGuess {
    px: (f64, f64),
    asked: Instant,
    placements: u64,
    /// The number of the request that asked (its low 16 bits). Every event carries the number of
    /// the last request the server had processed for this client, so an event with an earlier
    /// number happened before the answer and its movement is already in `px`.
    request: u16,
}

struct CaptureLoop {
    shared: Arc<CaptureShared>,
    sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>,
    ignore_xtest: bool,
    devices: HashMap<u16, DeviceKind>,
    keys: KeyTracker,
    last_position: Option<(f64, f64)>,
    pointer: Option<PointerGuess>,
}

impl CaptureLoop {
    fn grabbed(&self) -> bool {
        self.shared.grab_active.load(Ordering::Acquire)
    }

    fn ignored_device(&self, source: u16) -> bool {
        self.ignore_xtest && self.devices.get(&source).is_some_and(|d| d.xtest)
    }

    fn emit(&mut self, event: CapturedEvent) {
        let _ = (self.sink)(event);
    }

    /// `held` is what the server says is down at this event (core events only).
    fn on_key(&mut self, keycode: u32, down: bool, held: Option<xproto::KeyButMask>) {
        let Some(usage) = u8::try_from(keycode).ok().and_then(keymap::x11_keycode_to_hid) else {
            return;
        };
        // Seam's own count of the modifiers, kept in both states, and the server's word for a
        // chord whose modifiers went down before Seam was listening.
        let counted = self.keys.on_key(usage, down);
        let chord = xproto::KeyButMask::CONTROL | xproto::KeyButMask::MOD1 | xproto::KeyButMask::SHIFT;
        let stated = down && usage == keymap::hid::KEY_ESCAPE && held.is_some_and(|mask| mask.contains(chord));
        if (counted || stated) && self.grabbed() {
            tracing::warn!("emergency exit Ctrl+Alt+Shift+Esc: input is released on this computer");
            let transition = lock(&self.shared.transition);
            self.shared.release(&transition);
            drop(transition);
            self.emit(CapturedEvent::EmergencyRelease);
            return;
        }
        self.emit(CapturedEvent::Key { usage, down });
    }

    fn on_button(&mut self, detail: u32, down: bool) {
        match x_button(detail) {
            Some(XButton::Button(button)) => self.emit(CapturedEvent::Button { button, down }),
            Some(XButton::Wheel { dx, dy }) if down => self.emit(wheel_event(dx, dy)),
            _ => {}
        }
    }

    /// The pointer in pixels after a raw motion event. `moved` is the event's own movement in
    /// pixels, `None` for a device that reports positions.
    ///
    /// A raw event does not say where the pointer is. Asking the server for every event is a
    /// round trip on the hottest path, so in the middle of a display the position is worked out
    /// from the movement and the server is asked only now and then; near an edge, after the
    /// injector moved the pointer, and for devices that report positions, it is always asked.
    fn pointer_after(
        &mut self,
        moved: Option<(f64, f64)>,
        sequence: u16,
        desktop: &DesktopState,
    ) -> Option<(f64, f64)> {
        let placements = self.shared.desktop.placements.load(Ordering::Acquire);
        let now = Instant::now();
        if let (Some((dx, dy)), Some(known)) = (moved, self.pointer.as_mut()) {
            if known.placements == placements && now.duration_since(known.asked) < POINTER_TRUST {
                // Sequence numbers wrap at 65536; "not earlier" is within half the circle ahead.
                let after_the_answer = sequence.wrapping_sub(known.request) < 0x8000;
                let px = if after_the_answer { (known.px.0 + dx, known.px.1 + dy) } else { known.px };
                let logical = (px.0 / desktop.scale, px.1 / desktop.scale);
                if well_inside_a_display(logical, &desktop.rects, POINTER_EDGE_MARGIN) {
                    known.px = px;
                    return Some(px);
                }
            }
        }
        let cookie = self.shared.conn.query_pointer(self.shared.root).ok()?;
        let request = cookie.sequence_number() as u16;
        let reply = cookie.reply().ok()?;
        self.shared.desktop.pointer_queries.fetch_add(1, Ordering::Relaxed);
        let px = (f64::from(reply.root_x), f64::from(reply.root_y));
        self.pointer = Some(PointerGuess { px, asked: now, placements, request });
        Some(px)
    }

    fn on_raw_motion(&mut self, event: &xinput::RawMotionEvent) {
        let kind = self.devices.get(&event.sourceid).copied().unwrap_or_default();
        let desktop = self.shared.desktop.snapshot();
        let moved = (!kind.absolute).then(|| {
            let values: Vec<(i32, u32)> = event.axisvalues.iter().map(|v| (v.integral, v.frac)).collect();
            let (x, y) = raw_xy(&event.valuator_mask, &values);
            (x.unwrap_or(0.0), y.unwrap_or(0.0))
        });
        if moved == Some((0.0, 0.0)) {
            // A wheel or another axis of the device, not the pointer.
            return;
        }
        let Some(px) = self.pointer_after(moved, event.sequence, &desktop) else { return };
        let position = (px.0 / desktop.scale, px.1 / desktop.scale);
        let (dx, dy) = match moved {
            Some((x, y)) => (x / desktop.scale, y / desktop.scale),
            None => match desktop_bounds(&desktop.rects) {
                Some(bounds) => absolute_device_delta(self.last_position, position, bounds),
                None => (0.0, 0.0),
            },
        };
        self.last_position = Some(position);
        if dx == 0.0 && dy == 0.0 {
            return;
        }
        self.shared.desktop.local_motion.fetch_add(1, Ordering::Release);
        self.emit(CapturedEvent::Move { x: position.0, y: position.1, dx, dy });
    }

    fn on_grabbed_motion(&mut self, event: &xproto::MotionNotifyEvent) {
        let position = (i32::from(event.root_x), i32::from(event.root_y));
        let step = {
            let mut motion = lock(&self.shared.motion);
            let Some(motion) = motion.as_mut() else { return };
            let step = motion.on_motion(event.sequence, position);
            if step.warp {
                if let Some(sequence) = self.shared.warp_to(motion.park()) {
                    motion.note_warp(sequence);
                }
            }
            step
        };
        let Some((dx, dy)) = step.delta else { return };
        let scale = self.shared.desktop.scale();
        self.last_position = None;
        self.pointer = None;
        self.emit(CapturedEvent::Move {
            x: f64::from(position.0) / scale,
            y: f64::from(position.1) / scale,
            dx: f64::from(dx) / scale,
            dy: f64::from(dy) / scale,
        });
    }

    fn run(&mut self) {
        while let Ok(event) = self.shared.conn.wait_for_event() {
            if self.shared.stop.load(Ordering::Acquire) {
                break;
            }
            match event {
                Event::ClientMessage(_) => {
                    if self.shared.grab_refused.swap(false, Ordering::AcqRel) {
                        self.emit(CapturedEvent::EmergencyRelease);
                    }
                }
                Event::XinputHierarchy(_) => self.devices = read_devices(&self.shared.conn),
                // This computer has its own pointer: raw events, which no grab of another program
                // hides. The server withholds them from this client while Seam itself holds the
                // grab, so an event never arrives in both kinds (see the top of the file).
                Event::XinputRawMotion(e) if !self.ignored_device(e.sourceid) => self.on_raw_motion(&e),
                Event::XinputRawKeyPress(e) if !self.ignored_device(e.sourceid) => self.on_key(e.detail, true, None),
                Event::XinputRawKeyRelease(e) if !self.ignored_device(e.sourceid) => {
                    self.on_key(e.detail, false, None);
                }
                Event::XinputRawButtonPress(e) if !self.ignored_device(e.sourceid) => self.on_button(e.detail, true),
                Event::XinputRawButtonRelease(e) if !self.ignored_device(e.sourceid) => {
                    self.on_button(e.detail, false);
                }
                // Another computer has the cursor: the grab delivers everything, key repeats included.
                Event::MotionNotify(e) => self.on_grabbed_motion(&e),
                Event::KeyPress(e) => self.on_key(u32::from(e.detail), true, Some(e.state)),
                Event::KeyRelease(e) => self.on_key(u32::from(e.detail), false, Some(e.state)),
                Event::ButtonPress(e) => self.on_button(u32::from(e.detail), true),
                Event::ButtonRelease(e) => self.on_button(u32::from(e.detail), false),
                _ => {}
            }
        }
    }
}

impl Drop for CaptureLoop {
    fn drop(&mut self) {
        // The loop ended: by `stop`, because the X server went away, or by a panic. Either way
        // nothing may stay held, and `is_active` must say that capture is gone so the engine
        // stops grabbing.
        self.shared.running.store(false, Ordering::Release);
        let transition = lock(&self.shared.transition);
        self.shared.release(&transition);
    }
}

impl Capture for X11Capture {
    fn start(&mut self, sink: Box<dyn FnMut(CapturedEvent) -> bool + Send>) -> Result<()> {
        self.stop();
        let shared = self.open()?;
        let mut capture_loop = CaptureLoop {
            devices: read_devices(&shared.conn),
            shared: shared.clone(),
            sink,
            ignore_xtest: self.ignore_xtest,
            keys: KeyTracker::default(),
            last_position: None,
            pointer: None,
        };
        let thread = std::thread::Builder::new()
            .name("seam-x11-capture".into())
            .spawn(move || capture_loop.run())
            .context("start the capture thread")?;
        self.shared = Some(shared);
        self.thread = Some(thread);
        Ok(())
    }

    fn set_grab(&self, grab: bool) {
        if let Some(shared) = &self.shared {
            shared.set_grab(grab);
        }
    }

    fn stop(&mut self) {
        if let Some(shared) = self.shared.take() {
            shared.stop.store(true, Ordering::Release);
            shared.set_grab(false);
            shared.wake();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn is_active(&self) -> bool {
        self.shared.as_ref().is_some_and(|shared| shared.running.load(Ordering::Acquire))
    }
}

impl Drop for X11Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// Injection
// ---------------------------------------------------------------------------

/// While moves from another computer keep coming no farther apart than this, and this computer's
/// own devices have not moved, the pointer is taken to be where Seam last put it and the server
/// is not asked. The same rule and the same time as the Windows backend (`OS_CURSOR_RESYNC_IDLE`).
const CURSOR_TRUST_IDLE: Duration = Duration::from_millis(100);

struct InjectState {
    /// Where Seam last put the pointer, with the fraction of a pixel that the server cannot hold.
    cursor: Option<(u32, f64, f64)>,
    /// The same place in whole pixels, to notice that something else moved the pointer since.
    last_px: Option<(i16, i16)>,
    /// When Seam last put the pointer there, or last found it still there.
    confirmed: Option<Instant>,
    /// [`Desktop::local_motion`] at that moment.
    local_motion: u64,
    keys: BTreeSet<u8>,
    buttons: BTreeSet<u8>,
    wheel: WheelSteps,
}

pub struct X11Inject {
    conn: RustConnection,
    root: xproto::Window,
    desktop: Arc<Desktop>,
    state: Mutex<InjectState>,
    /// False once the connection to the server has failed. It does not come back: a connection
    /// that failed is closed.
    healthy: AtomicBool,
    /// Lets go of what this injector holds if the process ends without dropping it.
    watchdog: Option<Watchdog>,
}

impl X11Inject {
    pub(crate) fn new(display: Option<&str>, desktop: Arc<Desktop>) -> Result<Self> {
        Self::with_watchdog(display, desktop, true)
    }

    /// `watchdog: false` is for the test that shows what happens without one.
    fn with_watchdog(display: Option<&str>, desktop: Arc<Desktop>, watchdog: bool) -> Result<Self> {
        let (conn, root, _) = connect(display)?;
        conn.xtest_get_version(2, 2)?.reply().context("the XTEST extension is required")?;
        let watchdog = if watchdog {
            Watchdog::start(display)
                .inspect_err(|error| {
                    tracing::warn!(%error, "no release watchdog: a key held when Seam is killed stays down until Seam starts again");
                })
                .ok()
        } else {
            None
        };
        Ok(Self {
            conn,
            root,
            desktop,
            state: Mutex::new(InjectState {
                cursor: None,
                last_px: None,
                confirmed: None,
                local_motion: 0,
                keys: BTreeSet::new(),
                buttons: BTreeSet::new(),
                wheel: WheelSteps::new(120.0),
            }),
            healthy: AtomicBool::new(true),
            watchdog,
        })
    }

    #[cfg(test)]
    fn watchdog_pid(&self) -> Option<u32> {
        self.watchdog.as_ref().and_then(Watchdog::pid)
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) {
        if self.conn.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, self.root, x, y, 0).is_err() {
            self.healthy.store(false, Ordering::Release);
        }
    }

    fn flush(&self) {
        if self.conn.flush().is_err() {
            self.healthy.store(false, Ordering::Release);
        }
    }

    /// Ask the server where the pointer is: one round trip. Also takes what the server sent to
    /// this connection unasked (keyboard mapping notices, errors), which nothing else reads.
    fn pointer_px(&self) -> Option<(i16, i16)> {
        let reply = self.conn.query_pointer(self.root).ok()?.reply().ok();
        self.desktop.pointer_queries.fetch_add(1, Ordering::Relaxed);
        loop {
            match self.conn.poll_for_event() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    self.healthy.store(false, Ordering::Release);
                    break;
                }
            }
        }
        let reply = reply?;
        Some((reply.root_x, reply.root_y))
    }

    /// The pointer as `(display, x, y)`. Seam's own remembered place is used while the pointer is
    /// still on the pixel Seam put it on; otherwise the real pointer is the truth.
    ///
    /// `ask: false` is the path of a stream of moves: the server is asked only after a pause or
    /// after this computer's own devices moved, not for every move.
    fn current(&self, state: &mut InjectState, desktop: &DesktopState, ask: bool) -> (u32, f64, f64) {
        let local_motion = self.desktop.local_motion.load(Ordering::Acquire);
        if !ask && state.local_motion == local_motion {
            if let (Some(cursor), Some(confirmed)) = (state.cursor, state.confirmed) {
                if confirmed.elapsed() < CURSOR_TRUST_IDLE {
                    return cursor;
                }
            }
        }
        let px = self.pointer_px();
        state.local_motion = local_motion;
        state.confirmed = Some(Instant::now());
        if let (Some(cursor), Some(last)) = (state.cursor, state.last_px) {
            if px == Some(last) {
                return cursor;
            }
        }
        let fallback = desktop.rects.iter().find(|d| d.primary).or(desktop.rects.first()).map_or(0, |d| d.id);
        let (x, y) = px.unwrap_or((0, 0));
        let cursor = global_to_display_local(
            f64::from(x) / desktop.scale,
            f64::from(y) / desktop.scale,
            &desktop.rects,
            fallback,
        );
        state.cursor = Some(cursor);
        state.last_px = px;
        cursor
    }

    fn place(&self, state: &mut InjectState, desktop: &DesktopState, display_id: u32, x: f64, y: f64) {
        let (gx, gy) = display_local_to_global(&desktop.rects, display_id, x, y);
        let px = ((gx * desktop.scale).round() as i16, (gy * desktop.scale).round() as i16);
        self.fake(xproto::MOTION_NOTIFY_EVENT, 0, px.0, px.1);
        self.flush();
        self.desktop.placements.fetch_add(1, Ordering::Release);
        state.cursor = Some((display_id, x, y));
        state.last_px = Some(px);
        state.confirmed = Some(Instant::now());
    }

    fn release_all(&self) {
        let mut state = lock(&self.state);
        for key in std::mem::take(&mut state.keys) {
            self.fake(xproto::KEY_RELEASE_EVENT, key, 0, 0);
        }
        for button in std::mem::take(&mut state.buttons) {
            self.fake(xproto::BUTTON_RELEASE_EVENT, button, 0, 0);
        }
        self.flush();
    }

    fn click(&self, button: u8, times: i32) {
        for _ in 0..times {
            self.fake(xproto::BUTTON_PRESS_EVENT, button, 0, 0);
            self.fake(xproto::BUTTON_RELEASE_EVENT, button, 0, 0);
        }
    }
}

impl Inject for X11Inject {
    fn input_ready(&self) -> bool {
        self.healthy.load(Ordering::Acquire)
    }

    fn move_rel(&self, dx: f64, dy: f64) {
        let _ = self.move_rel_checked(dx, dy);
    }

    fn move_rel_checked(&self, dx: f64, dy: f64) -> MoveOutcome {
        let desktop = self.desktop.snapshot();
        let mut state = lock(&self.state);
        let (id, x, y) = self.current(&mut state, &desktop, false);
        let outcome = step_logical_cursor_checked(&desktop.rects, id, x, y, dx, dy);
        self.place(&mut state, &desktop, outcome.display_id, outcome.x, outcome.y);
        outcome
    }

    fn move_abs(&self, display_id: u32, x: f64, y: f64) {
        let desktop = self.desktop.snapshot();
        let mut state = lock(&self.state);
        self.place(&mut state, &desktop, display_id, x, y);
    }

    /// Refuses a display that is not there and a server that is gone, so the engine does not
    /// send a click after a pointer that was never placed.
    fn place_entry(&self, display_id: u32, x: f64, y: f64) -> bool {
        let desktop = self.desktop.snapshot();
        if !desktop.rects.iter().any(|d| d.id == display_id) {
            return false;
        }
        let mut state = lock(&self.state);
        self.place(&mut state, &desktop, display_id, x, y);
        self.healthy.load(Ordering::Acquire)
    }

    fn button(&self, b: Button, down: bool) {
        let detail = button_to_x(b);
        let mut state = lock(&self.state);
        if down {
            state.buttons.insert(detail);
            self.fake(xproto::BUTTON_PRESS_EVENT, detail, 0, 0);
        } else {
            state.buttons.remove(&detail);
            self.fake(xproto::BUTTON_RELEASE_EVENT, detail, 0, 0);
        }
        self.flush();
    }

    fn wheel(&self, dx: f64, dy: f64, precise: bool) {
        let (steps_x, steps_y) = lock(&self.state).wheel.push(dx, dy, precise);
        // The X wheel is buttons: 4 away from the user, 5 towards, 6 left, 7 right.
        self.click(if steps_y > 0 { 4 } else { 5 }, steps_y.abs());
        self.click(if steps_x > 0 { 7 } else { 6 }, steps_x.abs());
        if steps_x != 0 || steps_y != 0 {
            self.flush();
        }
    }

    fn scroll(&self, ev: ScrollEvent) {
        let precise = ev.precise || ev.device == PointerDevice::Trackpad;
        self.wheel(f64::from(ev.dx), f64::from(ev.dy), precise);
    }

    fn key(&self, usage: u16, down: bool) {
        let Some(keycode) = keymap::hid_to_x11_keycode(usage) else { return };
        let mut state = lock(&self.state);
        if down {
            state.keys.insert(keycode);
            self.fake(xproto::KEY_PRESS_EVENT, keycode, 0, 0);
        } else {
            state.keys.remove(&keycode);
            self.fake(xproto::KEY_RELEASE_EVENT, keycode, 0, 0);
        }
        self.flush();
    }

    /// The X server repeats a held key by itself, injected keys included.
    fn key_repeat(&self, _usage: u16) {}

    fn cursor_pos(&self) -> (u32, f64, f64) {
        let desktop = self.desktop.snapshot();
        let mut state = lock(&self.state);
        self.current(&mut state, &desktop, true)
    }
}

impl Drop for X11Inject {
    fn drop(&mut self) {
        self.release_all();
        // Only now: the watchdog acts when its pipe closes, and there is nothing left for it.
        drop(self.watchdog.take());
    }
}

// ---------------------------------------------------------------------------
// Start-up repair
// ---------------------------------------------------------------------------

/// Let go of every key and button the server's XTEST devices still hold.
///
/// Nobody holds an XTEST key with a finger, so anything down on those devices at start-up was left
/// by an injector that died, most likely Seam itself. Returns how many were released.
pub(crate) fn heal(display: Option<&str>) -> Result<usize> {
    let (conn, root, _) = connect(display)?;
    conn.xinput_xi_query_version(2, 2)?.reply()?;
    let mut released = 0;
    for (id, kind) in read_devices(&conn) {
        let Ok(id) = u8::try_from(id) else { continue };
        if !kind.xtest {
            continue;
        }
        let Ok(reply) = conn.xinput_query_device_state(id)?.reply() else { continue };
        for class in reply.classes {
            let (kind, bits) = match class.data {
                xinput::InputStateData::Key(keys) => (xproto::KEY_RELEASE_EVENT, keys.keys),
                xinput::InputStateData::Button(buttons) => (xproto::BUTTON_RELEASE_EVENT, buttons.buttons),
                _ => continue,
            };
            for detail in 1..=255u8 {
                if bits[usize::from(detail / 8)] & (1 << (detail % 8)) != 0 {
                    let _ = conn.xtest_fake_input(kind, detail, x11rb::CURRENT_TIME, root, 0, 0, 0)?;
                    released += 1;
                }
            }
        }
    }
    conn.flush()?;
    // One round trip, so the releases are processed before the connection closes.
    let _ = conn.get_input_focus()?.reply();
    Ok(released)
}

/// The X11 backend, or an error when the server cannot be reached or lacks XInput2 or XTEST.
pub(crate) fn backend(display: Option<&str>) -> Result<(X11Displays, X11Capture, X11Inject)> {
    let (displays, desktop) = X11Displays::new(display)?;
    let capture = X11Capture::new(display, desktop.clone());
    let inject = X11Inject::new(display, desktop)?;
    Ok((displays, capture, inject))
}

#[cfg(test)]
mod tests;
