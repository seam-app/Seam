//! The release watchdog of an X11 session: a second process that lets go of the keys and buttons
//! Seam was holding down for another computer when Seam is gone.
//!
//! The X server ends the grab of a client that disconnects, but it keeps every key and button
//! that was pressed through XTEST pressed, for ever. A process cannot clean up after its own
//! `SIGKILL`, and a `SIGTERM`, a `SIGINT` or a crash ends it without running a destructor either.
//! So the clean-up lives in another process: Seam starts a copy of its own program with
//! [`ARGUMENT`], connected by a pipe of which Seam holds the only writing end. The copy does
//! nothing but wait for the pipe to close, which the kernel does the moment Seam ends, however it
//! ends. Then it releases what the XTEST devices still hold ([`super::x11::heal`]) and exits.
//!
//! An injector that ends normally has let go of everything itself. It says so with one byte
//! before it closes the pipe, and the watchdog then exits without touching the server: a repair
//! releases everything the XTEST devices hold, also what another program or the next injector
//! pressed a moment ago.
//!
//! What it cannot cover: Seam and the watchdog ended in the same instant by something that kills
//! a whole group of processes with `SIGKILL` (a service manager stopping the session's unit, the
//! out-of-memory killer taking the whole group). Then the repair happens at the next start of
//! Seam, as before.
//!
//! Alternatives that were weighed, and why they do not work:
//! - A separate connection, or a separate process, that owns the injection, so that its end
//!   releases the keys: the server does not release XTEST input when the client that pressed it
//!   disconnects, so nothing is gained, and that process could itself be killed.
//! - Signal handlers that release before exiting: they cover `SIGTERM`, `SIGINT` and `SIGHUP`,
//!   not `SIGKILL`, not a crash inside the handler's own dependencies, and they would have to make
//!   X requests from a signal handler or race the main loop. The watchdog covers all of them with
//!   one mechanism, so no handler is installed.

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};

/// First argument of the watchdog process. Both Seam programs check for it before anything else.
pub(crate) const ARGUMENT: &str = "--x11-release-watchdog";

/// Written by an injector that has released everything itself: nothing is left to repair.
const NOTHING_HELD: u8 = b'c';

/// The longest the watchdog lives after Seam has ended, whatever the X server does.
const REPAIR_LIMIT_SECONDS: u32 = 5;

/// The parent's end. Dropping it, or the end of the process by any means, closes the pipe.
pub(crate) struct Watchdog {
    pipe: Option<ChildStdin>,
    child: Option<Child>,
}

#[cfg(not(test))]
fn command() -> Command {
    // The running program itself, also when its file was replaced by an update meanwhile.
    let mut command = Command::new("/proc/self/exe");
    command.arg0("seam-x11-release-watchdog").arg(ARGUMENT);
    command
}

/// A test program has no `main` of its own to check the argument: the watchdog is the helper
/// test below, run alone.
#[cfg(test)]
fn command() -> Command {
    let mut command = Command::new(std::env::current_exe().expect("the path of the test program"));
    command.arg0("seam-x11-release-watchdog").args([
        "--ignored",
        "--exact",
        "linux::watchdog::tests::helper_watchdog_process",
        "--nocapture",
    ]);
    command
}

impl Watchdog {
    /// `display` names an X server other than the session's (tests).
    pub(crate) fn start(display: Option<&str>) -> std::io::Result<Self> {
        let mut command = command();
        if let Some(display) = display {
            command.env("DISPLAY", display);
        }
        // The pipe is close-on-exec in this process, so no other program Seam starts inherits the
        // writing end and keeps the watchdog waiting.
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        let pipe = child.stdin.take();
        Ok(Self { pipe, child: Some(child) })
    }

    #[cfg(test)]
    pub(crate) fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }
}

impl Drop for Watchdog {
    fn drop(&mut self) {
        // A normal end: the injector has released everything already and says so. Waiting for
        // the watchdog to exit would hold up the caller, so a thread collects it.
        if let Some(mut pipe) = self.pipe.take() {
            let _ = pipe.write_all(&[NOTHING_HELD]);
        }
        if let Some(mut child) = self.child.take() {
            let _ = std::thread::Builder::new().name("seam-x11-watchdog-wait".into()).spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

/// If this process was started as the watchdog, be the watchdog and never return.
pub(crate) fn run_if_asked() {
    if std::env::args_os().nth(1).is_some_and(|first| first == ARGUMENT) {
        run();
    }
}

/// The watchdog process: wait until the parent is gone, release, exit.
pub(crate) fn run() -> ! {
    // SAFETY: plain system calls on this process itself, before it has any other thread that
    // could depend on signal dispositions.
    unsafe {
        // Whatever ends Seam usually arrives here too (a `pkill`, Ctrl+C in a terminal, the end
        // of the session). The watchdog has to outlive it by a moment to do its one job.
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT, libc::SIGPIPE] {
            libc::signal(signal, libc::SIG_IGN);
        }
        // Its own session: a signal to Seam's process group or terminal does not reach it.
        libc::setsid();
        libc::prctl(libc::PR_SET_NAME, c"seam-x11-watch".as_ptr());
    }
    let mut buffer = [0u8; 64];
    let mut nothing_held = false;
    loop {
        // SAFETY: reads into a buffer that lives for the call.
        let read = unsafe { libc::read(0, buffer.as_mut_ptr().cast(), buffer.len()) };
        match read {
            n if n > 0 => nothing_held |= buffer[..n as usize].contains(&NOTHING_HELD),
            n if n < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => continue,
            // End of file, or an error that makes waiting pointless: the parent is gone.
            _ => break,
        }
    }
    if nothing_held {
        std::process::exit(0);
    }
    // From here on the default action of every signal is wanted again: nothing may keep a process
    // that ignores signals alive at the end of a session.
    // SAFETY: as above.
    unsafe {
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
            libc::signal(signal, libc::SIG_DFL);
        }
        libc::alarm(REPAIR_LIMIT_SECONDS);
    }
    let _ = super::x11::heal(None);
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    /// Not a test of its own: the watchdog process of the X11 tests.
    #[test]
    #[ignore = "the watchdog process started by the X11 injector in tests"]
    fn helper_watchdog_process() {
        super::run();
    }
}
