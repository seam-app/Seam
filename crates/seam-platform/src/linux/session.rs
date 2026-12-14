//! Which display server this process talks to. Pure: the environment is passed in, so the
//! rules are tested on every system.

/// The kind of graphical session a Linux process runs in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    /// A Wayland compositor (`WAYLAND_DISPLAY`), with or without XWayland beside it.
    Wayland,
    /// An X server and no Wayland compositor.
    X11,
    /// No display server: a console, an ssh login, a service.
    None,
}

/// The parts of the environment that name the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionEnv {
    pub wayland_display: Option<String>,
    pub display: Option<String>,
    pub xdg_session_type: Option<String>,
    /// `SEAM_LINUX_SESSION`: `x11`, `wayland` or `none` overrides the detection (tests, and a
    /// user whose desktop exports misleading variables).
    pub forced: Option<String>,
}

impl SessionEnv {
    pub fn from_process() -> Self {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
        Self {
            wayland_display: var("WAYLAND_DISPLAY"),
            display: var("DISPLAY"),
            xdg_session_type: var("XDG_SESSION_TYPE"),
            forced: var("SEAM_LINUX_SESSION"),
        }
    }
}

/// A Wayland socket wins over `DISPLAY`: under a compositor `DISPLAY` is XWayland, which sees
/// and moves nothing outside its own windows. `XDG_SESSION_TYPE` decides nothing: a terminal
/// multiplexer or `su` can carry a stale one, and without a socket to connect to it is no use.
pub fn detect(env: &SessionEnv) -> Session {
    match env.forced.as_deref().map(str::trim) {
        Some("x11") => return Session::X11,
        Some("wayland") => return Session::Wayland,
        Some("none") => return Session::None,
        _ => {}
    }
    match (&env.wayland_display, &env.display) {
        (Some(_), _) => Session::Wayland,
        (None, Some(_)) => Session::X11,
        (None, None) => Session::None,
    }
}

/// Where the .deb and .rpm packages put the script that opens and closes `/dev/uinput`.
pub const WAYLAND_CONTROL_SCRIPT: &str = "/usr/share/seam/wayland-control.sh";

// The notes say what the permission costs, not only how to get it: with `/dev/uinput` open to a
// person, every program that person runs can type and click as them. Seam cannot narrow that
// to itself, so the person has to know it before allowing it and while it is allowed.
pub const NOTE_WAYLAND_RECEIVE_ONLY: &str = "This is a Wayland session: the other computers can control this one, but this computer's own mouse and keyboard stay here. To control the others from this computer, log in to an X11 (Xorg) session. Being controlled works because programs you run may create virtual input devices on this computer. That holds for every program you run, not only Seam.";
pub const NOTE_WAYLAND_NO_UINPUT_PACKAGE: &str = "This is a Wayland session, and Seam may not create its virtual mouse and keyboard here, so the other computers cannot control this one. Allowing it is your choice: it lets every program you run type and click as you, not only Seam. To allow it, run in a terminal: sudo sh /usr/share/seam/wayland-control.sh enable  Then log out and in again. An X11 (Xorg) session needs none of this.";
pub const NOTE_WAYLAND_NO_UINPUT: &str = "This is a Wayland session, and Seam may not create its virtual mouse and keyboard here, so the other computers cannot control this one. Allowing it is your choice: it lets every program you run type and click as you, not only Seam. To allow it, run Seam's install script again and answer yes, then log out and in again. An X11 (Xorg) session needs none of this.";
pub const NOTE_NO_SESSION: &str = "No graphical session was found (neither WAYLAND_DISPLAY nor DISPLAY is set), so there is no mouse, keyboard or screen to share.";

/// What a session can do: `(be driven by the others, drive the others, what to tell the user)`.
/// `uinput` (may this user open `/dev/uinput`) and `packaged` (is Seam installed from a package,
/// which ships the script that allows it) are asked only when the answer depends on them.
pub fn capabilities(
    session: Session,
    uinput: impl FnOnce() -> bool,
    packaged: impl FnOnce() -> bool,
) -> (bool, bool, Option<&'static str>) {
    match session {
        Session::X11 => (true, true, None),
        Session::Wayland if uinput() => (true, false, Some(NOTE_WAYLAND_RECEIVE_ONLY)),
        Session::Wayland if packaged() => (false, false, Some(NOTE_WAYLAND_NO_UINPUT_PACKAGE)),
        Session::Wayland => (false, false, Some(NOTE_WAYLAND_NO_UINPUT)),
        Session::None => (false, false, Some(NOTE_NO_SESSION)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_session_says_what_it_can_do() {
        let no = || false;
        let yes = || true;
        let not_asked = || -> bool { panic!("not asked") };
        // X11 needs no permission, so nothing about one is asked or said.
        assert_eq!(capabilities(Session::X11, not_asked, not_asked), (true, true, None));
        assert_eq!(capabilities(Session::Wayland, yes, not_asked), (true, false, Some(NOTE_WAYLAND_RECEIVE_ONLY)));
        assert_eq!(capabilities(Session::Wayland, no, yes), (false, false, Some(NOTE_WAYLAND_NO_UINPUT_PACKAGE)));
        assert_eq!(capabilities(Session::Wayland, no, no), (false, false, Some(NOTE_WAYLAND_NO_UINPUT)));
        assert_eq!(capabilities(Session::None, yes, yes), (false, false, Some(NOTE_NO_SESSION)));
    }

    #[test]
    fn every_wayland_note_says_what_the_permission_gives_away() {
        // The permission cannot be narrowed to Seam. Whoever allows it, or already has, is told.
        for note in [NOTE_WAYLAND_RECEIVE_ONLY, NOTE_WAYLAND_NO_UINPUT_PACKAGE, NOTE_WAYLAND_NO_UINPUT] {
            assert!(note.contains("every program you run"), "{note}");
            assert!(note.contains("not only Seam"), "{note}");
            assert!(note.contains("X11"), "{note}");
        }
        // The command the note gives is the script the packages ship.
        assert!(NOTE_WAYLAND_NO_UINPUT_PACKAGE.contains(&format!("sudo sh {WAYLAND_CONTROL_SCRIPT} enable")));
        assert!(!NOTE_WAYLAND_NO_UINPUT.contains(WAYLAND_CONTROL_SCRIPT));
    }

    fn env(wayland: Option<&str>, display: Option<&str>, kind: Option<&str>) -> SessionEnv {
        SessionEnv {
            wayland_display: wayland.map(str::to_owned),
            display: display.map(str::to_owned),
            xdg_session_type: kind.map(str::to_owned),
            forced: None,
        }
    }

    #[test]
    fn a_wayland_socket_wins_over_xwayland() {
        assert_eq!(detect(&env(Some("wayland-0"), Some(":0"), Some("wayland"))), Session::Wayland);
        assert_eq!(detect(&env(Some("wayland-0"), None, None)), Session::Wayland);
        // A stale session type from an X11 login does not hide the compositor.
        assert_eq!(detect(&env(Some("wayland-1"), Some(":1"), Some("x11"))), Session::Wayland);
    }

    #[test]
    fn an_x_server_alone_is_x11() {
        assert_eq!(detect(&env(None, Some(":0"), Some("x11"))), Session::X11);
        assert_eq!(detect(&env(None, Some(":99"), None)), Session::X11);
        // Xvfb under a Wayland login whose socket variable was cleared.
        assert_eq!(detect(&env(None, Some(":99"), Some("wayland"))), Session::X11);
    }

    #[test]
    fn nothing_to_connect_to_is_no_session() {
        assert_eq!(detect(&env(None, None, None)), Session::None);
        assert_eq!(detect(&env(None, None, Some("tty"))), Session::None);
        assert_eq!(detect(&env(None, None, Some("wayland"))), Session::None);
    }

    #[test]
    fn the_override_is_obeyed_and_an_unknown_one_is_ignored() {
        let mut e = env(Some("wayland-0"), Some(":0"), Some("wayland"));
        e.forced = Some("x11".into());
        assert_eq!(detect(&e), Session::X11);
        e.forced = Some("none".into());
        assert_eq!(detect(&e), Session::None);
        e.forced = Some("mir".into());
        assert_eq!(detect(&e), Session::Wayland);
    }
}
