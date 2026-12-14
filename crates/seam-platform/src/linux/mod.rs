//! Linux backends. Which one runs depends on the session: see [`session::detect`] and
//! the Linux section of `ARCHITECTURE.md`.
//!
//! Everything that needs no Linux system call is compiled for tests on every system, so the
//! rules are checked in the normal test run on the Windows development PC.

pub mod logic;
pub mod session;

#[cfg(target_os = "linux")]
mod null;
#[cfg(target_os = "linux")]
mod session_watch;
#[cfg(target_os = "linux")]
mod uinput;
#[cfg(target_os = "linux")]
mod watchdog;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(target_os = "linux")]
pub use native::*;

#[cfg(target_os = "linux")]
mod native {
    use super::null::{NullCapture, NullDisplays, NullInject};
    use super::session::{detect, Session, SessionEnv};
    use super::uinput::{self, UinputInject};
    use super::wayland::WaylandDisplays;
    use super::x11;
    use crate::{Capture, Displays, Inject, PermissionKind, PermissionStatus};

    fn session() -> Session {
        detect(&SessionEnv::from_process())
    }

    pub fn init_process() {}

    /// See [`crate::run_helper_process_if_asked`].
    pub fn run_helper_process_if_asked() {
        super::watchdog::run_if_asked();
    }

    /// A grab or a hidden pointer cannot outlive the process on Linux: the X server ends both when
    /// the connection closes. What can stay behind is a key or a button that Seam was holding
    /// down for another computer when it was killed, so that is what start-up repairs.
    pub fn heal_cursor() {
        if session() == Session::X11 {
            match x11::heal(None) {
                Ok(0) => {}
                Ok(released) => tracing::warn!(released, "released input left held by an earlier run"),
                Err(error) => tracing::debug!(%error, "start-up input repair skipped"),
            }
        }
    }

    pub fn backend() -> (Box<dyn Displays>, Box<dyn Capture>, Box<dyn Inject>) {
        match session() {
            Session::X11 => match x11::backend(None) {
                Ok((displays, capture, inject)) => {
                    return (Box::new(displays), Box::new(capture), Box::new(inject));
                }
                Err(error) => tracing::error!(%error, "the X11 input backend could not start"),
            },
            // A Wayland session can be driven by the other computers through a virtual pointer
            // and keyboard. It cannot yet drive them: that needs the compositor's input-capture
            // portal, which is designed and not built.
            Session::Wayland => match WaylandDisplays::new(None) {
                Ok(displays) => {
                    let inject: Box<dyn Inject> = match UinputInject::new(displays.source()) {
                        Ok(inject) => Box::new(inject),
                        Err(error) => {
                            tracing::warn!(%error, "no virtual input devices: this computer cannot be driven");
                            Box::new(NullInject)
                        }
                    };
                    return (Box::new(displays), Box::new(NullCapture), inject);
                }
                Err(error) => tracing::error!(%error, "the Wayland monitor list could not be read"),
            },
            Session::None => {}
        }
        (Box::new(NullDisplays), Box::new(NullCapture), Box::new(NullInject))
    }

    /// Whether the virtual input devices of a Wayland session can be created.
    pub fn uinput_available() -> bool {
        uinput::available()
    }

    /// On Linux the two fields mean: `accessibility`, other computers can drive this one;
    /// `input_monitoring`, this one's mouse and keyboard can drive the others. Nothing here is a
    /// system prompt, so the note says what to do.
    pub fn permissions() -> PermissionStatus {
        let (accessibility, input_monitoring, note) = super::session::capabilities(session(), uinput_available, || {
            std::path::Path::new(super::session::WAYLAND_CONTROL_SCRIPT).is_file()
        });
        PermissionStatus { accessibility, input_monitoring, elevated: false, note: note.map(str::to_owned) }
    }

    pub fn request_permissions() {}

    pub fn request_permission(_kind: PermissionKind) {}
}
