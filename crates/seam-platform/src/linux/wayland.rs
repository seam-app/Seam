//! The monitor layout of a Wayland session, from `wl_output` and `xdg-output`.
//!
//! Only reading: a Wayland client cannot move the pointer, see it, or rearrange monitors. The
//! layout is what the virtual pointer in `uinput.rs` needs to turn a place on a display into a
//! place on the desktop.

use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{anyhow, Context, Result};
use seam_proto::DisplayInfo;
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};

use super::logic::{wayland_outputs_to_displays, WaylandOutput};
use super::session_watch::SessionWatch;
use crate::{Displays, EnvironmentSink};

struct Output {
    wl: wl_output::WlOutput,
    xdg: Option<ZxdgOutputV1>,
    info: WaylandOutput,
}

#[derive(Default)]
struct State {
    outputs: Vec<Output>,
    manager: Option<ZxdgOutputManagerV1>,
    dirty: bool,
}

impl State {
    fn output(&mut self, global: u32) -> Option<&mut WaylandOutput> {
        self.dirty = true;
        self.outputs.iter_mut().find(|o| o.info.global == global).map(|o| &mut o.info)
    }

    fn attach_xdg(&mut self, qh: &QueueHandle<Self>) {
        let Some(manager) = &self.manager else { return };
        for output in self.outputs.iter_mut().filter(|o| o.xdg.is_none()) {
            output.xdg = Some(manager.get_xdg_output(&output.wl, qh, output.info.global));
        }
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        let infos: Vec<WaylandOutput> = self.outputs.iter().map(|o| o.info.clone()).collect();
        wayland_outputs_to_displays(&infos)
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global { name, interface, version } => match interface.as_str() {
                "wl_output" => {
                    let wl = registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, name);
                    let info = WaylandOutput { global: name, scale_factor: 1, ..Default::default() };
                    state.outputs.push(Output { wl, xdg: None, info });
                    state.dirty = true;
                }
                "zxdg_output_manager_v1" => {
                    state.manager = Some(registry.bind::<ZxdgOutputManagerV1, _, _>(name, version.min(3), qh, ()));
                }
                _ => {}
            },
            wl_registry::Event::GlobalRemove { name } => {
                // A monitor was unplugged. The compositor keeps its side of each object until the
                // client says it is done with it.
                for gone in state.outputs.iter().filter(|o| o.info.global == name) {
                    if let Some(xdg) = &gone.xdg {
                        xdg.destroy();
                    }
                    if gone.wl.version() >= 3 {
                        gone.wl.release();
                    }
                }
                state.outputs.retain(|o| o.info.global != name);
                state.dirty = true;
            }
            _ => {}
        }
        state.attach_xdg(qh);
    }
}

impl Dispatch<wl_output::WlOutput, u32> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.output(*global) else { return };
        match event {
            wl_output::Event::Geometry { x, y, transform, .. } => {
                info.position = (x, y);
                info.rotated = matches!(
                    transform,
                    WEnum::Value(
                        wl_output::Transform::_90
                            | wl_output::Transform::_270
                            | wl_output::Transform::Flipped90
                            | wl_output::Transform::Flipped270
                    )
                );
            }
            wl_output::Event::Mode { flags, width, height, .. } => {
                if matches!(flags, WEnum::Value(f) if f.contains(wl_output::Mode::Current)) {
                    info.mode = Some((width, height));
                }
            }
            wl_output::Event::Scale { factor } => info.scale_factor = factor,
            wl_output::Event::Name { name } => info.name = name,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, u32> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        global: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(info) = state.output(*global) else { return };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => info.logical_position = Some((x, y)),
            zxdg_output_v1::Event::LogicalSize { width, height } => info.logical_size = Some((width, height)),
            zxdg_output_v1::Event::Name { name } if info.name.is_empty() => info.name = name,
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputManagerV1, ()> for State {
    fn event(_: &mut Self, _: &ZxdgOutputManagerV1, _: <ZxdgOutputManagerV1 as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

type DisplayCallback = Arc<Mutex<Option<Box<dyn Fn() + Send>>>>;

pub struct WaylandDisplays {
    cache: Arc<Mutex<Vec<DisplayInfo>>>,
    callback: DisplayCallback,
    /// Closing this end wakes the watcher thread and ends it.
    stop: Option<UnixStream>,
    thread: Option<JoinHandle<()>>,
    /// Sleep, lock and session switch, once the engine has asked for them.
    session: Mutex<Option<SessionWatch>>,
}

/// Wait until the compositor has sent something or `stop` was closed. `false` means stop.
fn wait_for_events(queue: &wayland_client::EventQueue<State>, stop: &UnixStream) -> bool {
    let _ = queue.flush();
    // `None`: events are already waiting to be dispatched.
    let Some(guard) = queue.prepare_read() else { return true };
    let mut fds = [
        libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: stop.as_raw_fd(), events: libc::POLLIN, revents: 0 },
    ];
    loop {
        // SAFETY: two descriptors that stay open for the call, in an array of that length.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if ready >= 0 {
            break;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
    if fds[1].revents != 0 {
        return false;
    }
    match guard.read() {
        Ok(_) => true,
        Err(wayland_client::backend::WaylandError::Io(error)) => error.kind() == std::io::ErrorKind::WouldBlock,
        Err(_) => false,
    }
}

fn connect(socket: Option<&str>) -> Result<Connection> {
    match socket {
        None => Connection::connect_to_env().context("connect to the Wayland compositor"),
        Some(name) => {
            let mut path = PathBuf::from(name);
            if path.is_relative() {
                let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))?;
                path = PathBuf::from(runtime).join(name);
            }
            let stream = UnixStream::connect(&path).context("connect to the Wayland socket")?;
            Connection::from_socket(stream).context("start the Wayland connection")
        }
    }
}

impl WaylandDisplays {
    /// Reads the layout once and starts the thread that keeps it current until this is dropped
    /// or the compositor goes away. `socket` names a compositor other than the session's (tests).
    pub(crate) fn new(socket: Option<&str>) -> Result<Self> {
        let conn = connect(socket)?;
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut state = State::default();
        // The globals, then what each output says about itself, then xdg-output's answer.
        for _ in 0..3 {
            queue.roundtrip(&mut state).context("read the Wayland outputs")?;
        }
        let cache = Arc::new(Mutex::new(state.displays()));
        let callback: DisplayCallback = Arc::new(Mutex::new(None));
        state.dirty = false;

        let shared = cache.clone();
        let notify = callback.clone();
        let (stop, stopped) = UnixStream::pair().context("make the watcher's stop signal")?;
        let thread = std::thread::Builder::new()
            .name("seam-wayland-displays".into())
            .spawn(move || {
                let _keep = _registry;
                while wait_for_events(&queue, &stopped) && queue.dispatch_pending(&mut state).is_ok() {
                    if !std::mem::take(&mut state.dirty) {
                        continue;
                    }
                    let next = state.displays();
                    let changed = {
                        let mut current = shared.lock().unwrap_or_else(|e| e.into_inner());
                        let changed = *current != next;
                        *current = next;
                        changed
                    };
                    if changed {
                        if let Some(cb) = notify.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                            cb();
                        }
                    }
                }
            })
            .context("start the display watcher")?;
        Ok(Self { cache, callback, stop: Some(stop), thread: Some(thread), session: Mutex::new(None) })
    }

    /// The live layout for the virtual pointer.
    pub(crate) fn source(&self) -> super::uinput::DisplaySource {
        let cache = self.cache.clone();
        Arc::new(move || cache.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

impl Drop for WaylandDisplays {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            // The callback runs on the watcher thread; if it is what drops this, do not wait for
            // the thread from inside itself.
            if thread.thread().id() != std::thread::current().id() {
                let _ = thread.join();
            }
        }
    }
}

impl Displays for WaylandDisplays {
    fn list(&self) -> Vec<DisplayInfo> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn watch(&self, cb: Box<dyn Fn() + Send>) {
        *self.callback.lock().unwrap_or_else(|e| e.into_inner()) = Some(cb);
    }

    fn watch_with_environment(&self, cb: Box<dyn Fn() + Send>, sink: EnvironmentSink) {
        self.watch(cb);
        *self.session.lock().unwrap_or_else(|e| e.into_inner()) = SessionWatch::start(sink);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Against a real compositor: CI starts a headless Weston with one output of 1280 x 720 logical
    /// pixels at scale 2 (2560 x 1440 real ones) and names its socket in `SEAM_WAYLAND_TEST_DISPLAY`.
    #[test]
    fn outputs_of_a_real_compositor_are_listed() {
        let Ok(socket) = std::env::var("SEAM_WAYLAND_TEST_DISPLAY") else {
            assert!(
                std::env::var("SEAM_REQUIRE_LINUX_TESTS").is_err(),
                "SEAM_WAYLAND_TEST_DISPLAY is not set but the Linux tests are required"
            );
            eprintln!("skipped: SEAM_WAYLAND_TEST_DISPLAY is not set");
            return;
        };
        let displays = WaylandDisplays::new(Some(&socket)).expect("connect to the test compositor");
        let list = displays.list();
        assert_eq!(list.len(), 1, "{list:?}");
        let d = &list[0];
        assert_eq!((d.local_x, d.local_y, d.width, d.height, d.scale, d.primary), (0, 0, 1280, 720, 2.0, true), "{d:?}");
        assert_ne!(d.id, 0);
        assert_eq!((displays.source())(), list);

        // LNX-17. Dropping the list ends its watcher thread and closes its connection.
        drop(displays);
        let threads = || std::fs::read_dir("/proc/self/task").map(Iterator::count).unwrap_or(0);
        let before = threads();
        for _ in 0..20 {
            let again = WaylandDisplays::new(Some(&socket)).expect("connect to the test compositor");
            assert_eq!(again.list().len(), 1);
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while threads() > before && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(threads() <= before, "{before} threads before, {} after", threads());
    }
}
