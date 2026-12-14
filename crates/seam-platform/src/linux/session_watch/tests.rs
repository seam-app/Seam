//! The session watcher against a stand-in for `systemd-logind`.
//!
//! The stand-in takes the login manager's name on the *session* bus that `dbus-run-session`
//! starts for the test, and the watcher is pointed at that bus. So this checks Seam's side: what
//! it asks for, what it listens to and what it tells the engine. It does not check what a real
//! login manager does when a real computer sleeps or locks.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use zbus::object_server::SignalEmitter;
use zbus::zvariant::ObjectPath;

use super::*;

const SESSION_PATH: &str = "/org/freedesktop/login1/session/_31";
const WAIT: Duration = Duration::from_secs(5);

/// The stand-in's end of every delay lock it handed out.
type Delays = Arc<Mutex<Vec<UnixStream>>>;

struct Manager {
    delays: Delays,
}

#[zbus::interface(name = "org.freedesktop.login1.Manager")]
impl Manager {
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, _pid: u32) -> zbus::fdo::Result<OwnedObjectPath> {
        Ok(ObjectPath::try_from(SESSION_PATH).expect("a valid path").into())
    }

    fn inhibit(&self, what: &str, _who: &str, _why: &str, mode: &str) -> zbus::fdo::Result<OwnedFd> {
        if (what, mode) != ("sleep", "delay") {
            return Err(zbus::fdo::Error::InvalidArgs(format!("unexpected lock {what} {mode}")));
        }
        let (ours, theirs) = UnixStream::pair().map_err(|e| zbus::fdo::Error::Failed(e.to_string()))?;
        self.delays.lock().unwrap().push(ours);
        Ok(std::os::fd::OwnedFd::from(theirs).into())
    }

    #[zbus(signal)]
    async fn prepare_for_sleep(emitter: &SignalEmitter<'_>, start: bool) -> zbus::Result<()>;
}

struct Session {
    locked: bool,
    active: bool,
}

#[zbus::interface(name = "org.freedesktop.login1.Session")]
impl Session {
    #[zbus(property)]
    fn locked_hint(&self) -> bool {
        self.locked
    }

    #[zbus(property)]
    fn active(&self) -> bool {
        self.active
    }
}

fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// The other end of a delay lock was closed: Seam let the computer go to sleep.
fn released(lock: &UnixStream) -> bool {
    lock.set_nonblocking(true).unwrap();
    let mut byte = [0u8; 1];
    matches!((&*lock).read(&mut byte), Ok(0))
}

#[test]
fn sleep_lock_and_session_switch_reach_the_engine() {
    if std::env::var("SEAM_LOGIND_TEST").map_or(true, |v| v != "1") {
        eprintln!("skipped: SEAM_LOGIND_TEST is not 1");
        return;
    }
    futures::executor::block_on(async {
        let delays: Delays = Arc::default();
        let server = zbus::connection::Builder::session()
            .unwrap()
            .name(LOGIN)
            .unwrap()
            .serve_at(MANAGER_PATH, Manager { delays: delays.clone() })
            .unwrap()
            .serve_at(SESSION_PATH, Session { locked: true, active: true })
            .unwrap()
            .build()
            .await
            .expect("a session bus private to this test (dbus-run-session)");
        let manager = server.object_server().interface::<_, Manager>(MANAGER_PATH).await.unwrap();
        let session = server.object_server().interface::<_, Session>(SESSION_PATH).await.unwrap();

        let seen: Arc<Mutex<Vec<(u8, bool)>>> = Arc::default();
        let sink: EnvironmentSink = {
            let seen = seen.clone();
            Arc::new(move |block, on| seen.lock().unwrap().push((block as u8, on)))
        };
        let saw = |block: InputBlock, on: bool| wait_until(|| seen.lock().unwrap().contains(&(block as u8, on)));
        let delays_taken = |count: usize| wait_until(|| delays.lock().unwrap().len() == count);

        let client = Connection::session().await.unwrap();
        let watcher = Watcher::new(client, sink).await.expect("the watcher finds its session");
        let watch = SessionWatch::run(watcher).expect("the watcher thread starts");

        // It asks the computer to wait before sleeping, and reports that the screen was locked
        // already when it started.
        assert!(delays_taken(1), "no delay lock was taken");
        assert!(saw(InputBlock::Lock, true), "the lock that was already on was not reported");
        assert!(!seen.lock().unwrap().contains(&(InputBlock::Session as u8, true)));

        // The screen is unlocked, locked and unlocked again.
        seen.lock().unwrap().clear();
        session.get_mut().await.locked = false;
        session.get().await.locked_hint_changed(session.signal_emitter()).await.unwrap();
        assert!(saw(InputBlock::Lock, false));
        session.get_mut().await.locked = true;
        session.get().await.locked_hint_changed(session.signal_emitter()).await.unwrap();
        assert!(saw(InputBlock::Lock, true));
        session.get_mut().await.locked = false;
        session.get().await.locked_hint_changed(session.signal_emitter()).await.unwrap();
        assert!(wait_until(|| seen.lock().unwrap().last() == Some(&(InputBlock::Lock as u8, false))));

        // Another session comes to the front (a text console), and this one comes back.
        session.get_mut().await.active = false;
        session.get().await.active_changed(session.signal_emitter()).await.unwrap();
        assert!(saw(InputBlock::Session, true));
        session.get_mut().await.active = true;
        session.get().await.active_changed(session.signal_emitter()).await.unwrap();
        assert!(saw(InputBlock::Session, false));

        // The computer goes to sleep: the engine is told first, then the delay lock is given up.
        assert!(!released(&delays.lock().unwrap()[0]), "the delay lock is held until then");
        Manager::prepare_for_sleep(manager.signal_emitter(), true).await.unwrap();
        assert!(saw(InputBlock::System, true));
        assert!(wait_until(|| released(&delays.lock().unwrap()[0])), "Seam kept the computer from sleeping");
        // And wakes: the block ends and a new delay lock is taken for the next time.
        Manager::prepare_for_sleep(manager.signal_emitter(), false).await.unwrap();
        assert!(saw(InputBlock::System, false));
        assert!(delays_taken(2), "no new delay lock after waking");

        // Dropping the watch ends its thread (this would hang otherwise) and gives the lock up.
        drop(watch);
        assert!(wait_until(|| released(&delays.lock().unwrap()[1])));
    });
}
