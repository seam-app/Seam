//! The wait for a keyring prompt, against a stand-in keyring.
//!
//! The stand-in takes the keyring's name on the session bus that `dbus-run-session` starts for
//! the test, so no real keyring may run on that bus. This checks Seam's side only: that each
//! way a prompt can end, or never end, gives the worker back within a set time.

use std::time::Instant;

use zbus::object_server::SignalEmitter;

use super::*;

const PROMPT_PATH: &str = "/org/freedesktop/secrets/prompt/p1";

/// What the stand-in does with a prompt.
#[derive(Clone, Copy, Debug)]
enum Keyring {
    /// The person unlocks the keyring.
    Answers,
    /// The person leaves the prompt open; the keyring closes it when Seam dismisses it.
    AnswersOnlyWhenDismissed,
    /// The keyring is stuck: it takes the calls and never reports anything.
    NeverAnswers,
}

struct StandIn(Keyring);

fn failed(error: zbus::Error) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(error.to_string())
}

#[zbus::interface(name = "org.freedesktop.Secret.Prompt")]
impl StandIn {
    async fn prompt(&self, _window: &str, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        if matches!(self.0, Keyring::Answers) {
            Self::completed(&emitter, false, Value::from("")).await.map_err(failed)?;
        }
        Ok(())
    }

    async fn dismiss(&self, #[zbus(signal_emitter)] emitter: SignalEmitter<'_>) -> zbus::fdo::Result<()> {
        if matches!(self.0, Keyring::AnswersOnlyWhenDismissed) {
            Self::completed(&emitter, true, Value::from("")).await.map_err(failed)?;
        }
        Ok(())
    }

    #[zbus(signal)]
    async fn completed(emitter: &SignalEmitter<'_>, dismissed: bool, result: Value<'_>) -> zbus::Result<()>;
}

/// Threads of this process that wait for a prompt (the kernel keeps 15 bytes of a thread's name).
fn waiting_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .into_iter()
        .flatten()
        .flatten()
        .filter(|task| std::fs::read_to_string(task.path().join("comm")).is_ok_and(|name| name.trim() == "seam-keyring-pr"))
        .count()
}

#[test]
fn every_way_a_prompt_can_end_gives_the_worker_back() {
    if !std::env::var("SEAM_KEYRING_PROMPT_TEST").is_ok_and(|v| v == "1") {
        eprintln!("skipped: SEAM_KEYRING_PROMPT_TEST is not 1");
        return;
    }
    let prompt = OwnedObjectPath::try_from(PROMPT_PATH).unwrap();
    let wait = Duration::from_millis(400);
    for (keyring, expected) in [
        (Keyring::Answers, None),
        (Keyring::AnswersOnlyWhenDismissed, Some("the keyring stayed locked")),
        (Keyring::NeverAnswers, Some("the keyring does not answer")),
    ] {
        let service = zbus::blocking::connection::Builder::session()
            .unwrap()
            .name(BUS)
            .unwrap()
            .serve_at(PROMPT_PATH, StandIn(keyring))
            .unwrap()
            .build()
            .expect("the stand-in keyring takes the keyring's name; no real keyring may run on this bus");

        let conn = connect().unwrap();
        let started = Instant::now();
        let outcome = settle_prompt_within(&conn, &prompt, wait, wait);
        let took = started.elapsed();
        println!("{keyring:?}: {:?} after {took:?}", outcome.as_ref().map_err(|e| e.to_string()));
        assert_eq!(outcome.as_ref().err().map(|e| e.to_string()).as_deref(), expected, "{keyring:?}");
        match keyring {
            Keyring::Answers => assert!(took < wait, "an answered prompt is not waited out"),
            Keyring::AnswersOnlyWhenDismissed => assert!(took >= wait && took < 2 * wait + Duration::from_secs(2)),
            // Before the fix this case never returned at all.
            Keyring::NeverAnswers => assert!(took >= 2 * wait && took < 2 * wait + Duration::from_secs(3)),
        }
        // The thread that waited for the signal ends too, also when no signal ever came.
        let deadline = Instant::now() + Duration::from_secs(5);
        while waiting_threads() > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(waiting_threads(), 0, "{keyring:?}: a thread still waits for the keyring");

        service.release_name(BUS).unwrap();
        drop(service);
    }
}
