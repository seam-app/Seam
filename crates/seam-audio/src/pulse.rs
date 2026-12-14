//! Talking to the sound server (PulseAudio, or PipeWire's `pipewire-pulse`) without ever waiting
//! for it longer than a set time.
//!
//! A sound server that was restarted closes its connections, and every question on them fails
//! at once. A server that is stopped but still there (a debugger, a frozen session) answers
//! nothing at all: a plain wait for it would hold the audio thread, and with it `stop()`, for
//! as long as that lasts.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use pulseaudio::Client;

use crate::AudioError;

/// How long one question to the sound server may stay unanswered.
pub(crate) const ANSWER_LIMIT: Duration = Duration::from_secs(3);

struct Unpark(std::thread::Thread);

impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Waits on this thread for `future`, for at most `limit`, and no longer once `stop` is set.
/// `None`: there was no answer.
pub(crate) fn wait_for<F: Future>(future: F, limit: Duration, stop: &AtomicBool) -> Option<F::Output> {
    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let deadline = Instant::now() + limit;
    loop {
        if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
            return Some(output);
        }
        let now = Instant::now();
        if now >= deadline || stop.load(Ordering::Acquire) {
            return None;
        }
        // Woken by the answer, by whoever set `stop`, or by nothing at all: the loop looks again.
        std::thread::park_timeout(deadline - now);
    }
}

/// Opens connections to the sound server. Connecting cannot be given a time limit from outside,
/// so each attempt runs on a thread of its own, and while one attempt is still waiting no second
/// one is started: a server that never answers costs one waiting thread, not one per retry.
#[derive(Default)]
pub(crate) struct Connector {
    pending: Option<Receiver<Result<Client, String>>>,
}

impl Connector {
    pub(crate) fn connect(&mut self) -> Result<Client, AudioError> {
        let attempt = match self.pending.take() {
            Some(attempt) => attempt,
            None => {
                let (answer, attempt) = mpsc::channel();
                std::thread::Builder::new()
                    .name("seam-audio-connect".into())
                    .spawn(move || {
                        let _ = answer.send(Client::from_env(c"Seam").map_err(|e| e.to_string()));
                    })
                    .map_err(|e| AudioError::Backend(format!("start the connection thread: {e}")))?;
                attempt
            }
        };
        match attempt.recv_timeout(ANSWER_LIMIT) {
            Ok(Ok(client)) => Ok(client),
            Ok(Err(error)) => {
                Err(AudioError::Backend(format!("no PulseAudio or PipeWire sound server was found: {error}")))
            }
            Err(RecvTimeoutError::Timeout) => {
                self.pending = Some(attempt);
                Err(AudioError::Backend("the sound server does not answer".into()))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(AudioError::Backend("connecting to the sound server failed".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_that_is_never_answered_is_given_up() {
        let never = std::future::pending::<()>();
        let stop = AtomicBool::new(false);
        let started = Instant::now();
        assert_eq!(wait_for(never, Duration::from_millis(60), &stop), None);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(60) && waited < Duration::from_secs(2), "{waited:?}");
    }

    #[test]
    fn stopping_ends_the_wait_at_once() {
        let stop = Arc::new(AtomicBool::new(false));
        let waiting = std::thread::current();
        let stopper = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                stop.store(true, Ordering::Release);
                waiting.unpark();
            })
        };
        let started = Instant::now();
        assert_eq!(wait_for(std::future::pending::<()>(), Duration::from_secs(30), &stop), None);
        assert!(started.elapsed() < Duration::from_secs(5));
        stopper.join().unwrap();
    }

    #[test]
    fn an_answer_that_comes_later_from_another_thread_is_received() {
        let (answer, question) = futures::channel::oneshot::channel::<u32>();
        let answering = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            answer.send(7).unwrap();
        });
        let stop = AtomicBool::new(false);
        assert_eq!(wait_for(question, Duration::from_secs(10), &stop), Some(Ok(7)));
        answering.join().unwrap();
    }
}
