//! In-process stage timestamps for the mock loopback input benchmark.

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use seam_proto::Message;

/// Chronological boundaries of an input event. No identifiers or timings go on the wire.
#[derive(Clone, Copy)]
pub enum Stage {
    Capture,
    Engine,
    LockRequest,
    LockAcquired,
    ActionsReady,
    Enqueue,
    Encode,
    Send,
    Receive,
    Decode,
    Inject,
}

/// Per-stage samples in arrival order. Motion carries its sequence on the network stages
/// and its delivered unit-delta count at injection. Reliable events use TCP order.
pub type Marks = [Vec<(u64, Instant)>; 11];

// Separate locks so a capture timestamp never contends with the socket or inject threads.
static MARKS: [Mutex<Vec<(u64, Instant)>>; 11] = [const { Mutex::new(Vec::new()) }; 11];
static ENABLED: AtomicBool = AtomicBool::new(false);
static INPUT_WRITES: AtomicUsize = AtomicUsize::new(0);
static MAX_HIGH_QUEUE: AtomicUsize = AtomicUsize::new(0);
static PACER_SLEEPS: Mutex<Vec<(u64, u64)>> = Mutex::new(Vec::new());
static SNAPSHOT_HOLDS: Mutex<Vec<u64>> = Mutex::new(Vec::new());

pub fn start(capacity: usize) {
    PACER_SLEEPS.lock().expect("pacer trace lock").clear();
    SNAPSHOT_HOLDS.lock().expect("snapshot trace lock").clear();
    INPUT_WRITES.store(0, Ordering::Relaxed);
    MAX_HIGH_QUEUE.store(0, Ordering::Relaxed);
    for stage in &MARKS {
        let mut marks = stage.lock().expect("input trace lock");
        marks.clear();
        marks.reserve(capacity);
    }
    ENABLED.store(true, Ordering::Release);
}

pub fn finish() -> Marks {
    ENABLED.store(false, Ordering::Release);
    std::array::from_fn(|i| std::mem::take(&mut *MARKS[i].lock().expect("input trace lock")))
}

fn at(stage: Stage, seq: u64, time: Instant) {
    if ENABLED.load(Ordering::Acquire) {
        MARKS[stage as usize]
            .lock()
            .expect("input trace lock")
            .push((seq, time));
    }
}

pub fn mark(stage: Stage, seq: u64) {
    at(stage, seq, Instant::now());
}

pub fn is_reliable_input(msg: &Message) -> bool {
    matches!(
        msg,
        Message::Key { .. } | Message::MouseButton { .. } | Message::Scroll { .. }
    )
}

/// Count application writes and the largest observed ready queue behind an input frame.
pub fn writer_queue(msg: &Message, remaining: usize) {
    if ENABLED.load(Ordering::Acquire) && is_reliable_input(msg) {
        MAX_HIGH_QUEUE.fetch_max(remaining, Ordering::Relaxed);
    }
}

pub fn input_write() {
    if ENABLED.load(Ordering::Acquire) {
        INPUT_WRITES.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn writer_counts() -> (usize, usize) {
    (
        INPUT_WRITES.load(Ordering::Relaxed),
        MAX_HIGH_QUEUE.load(Ordering::Relaxed),
    )
}

/// Record after releasing HotState so the recorder itself cannot block a capture.
pub fn snapshot_hold(elapsed: Duration) {
    if ENABLED.load(Ordering::Acquire) {
        SNAPSHOT_HOLDS
            .lock()
            .expect("snapshot trace lock")
            .push(elapsed.as_micros() as u64);
    }
}

pub fn take_snapshot_holds() -> Vec<u64> {
    std::mem::take(&mut *SNAPSHOT_HOLDS.lock().expect("snapshot trace lock"))
}

pub fn message(stage: Stage, msg: &Message) {
    if is_reliable_input(msg) {
        mark(stage, 0);
    }
}

pub fn received(seq: u64, recv: Instant, decoded: Instant) {
    at(Stage::Receive, seq, recv);
    at(Stage::Decode, seq, decoded);
}

/// Both mock endpoints advertise the relay's loopback port during the impairment benchmark.
pub static LOOPBACK_RELAY_PORT: AtomicU16 = AtomicU16::new(0);

/// RX socket timeout, UDP sender deadline, heartbeat and peer watchdog expirations.
#[cfg(test)]
pub static TIMER_WAKES: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

pub fn pacer_sleep(requested: Duration, actual: Duration) {
    if ENABLED.load(Ordering::Acquire) {
        PACER_SLEEPS
            .lock()
            .expect("pacer trace lock")
            .push((requested.as_micros() as u64, actual.as_micros() as u64));
    }
}

pub fn take_pacer_sleeps() -> Vec<(u64, u64)> {
    std::mem::take(&mut *PACER_SLEEPS.lock().expect("pacer trace lock"))
}

static COLD_DEQUEUES: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
static COLD_ENABLED: AtomicBool = AtomicBool::new(false);

pub fn start_cold_dequeues(count: usize) {
    let mut samples = COLD_DEQUEUES.lock().expect("cold trace lock");
    samples.clear();
    samples.reserve(count);
    COLD_ENABLED.store(true, Ordering::Release);
}

pub fn motion_dequeued() {
    if COLD_ENABLED.load(Ordering::Acquire) {
        let at = Instant::now();
        COLD_DEQUEUES.lock().expect("cold trace lock").push(at);
    }
}

pub fn finish_cold_dequeues() -> Vec<Instant> {
    COLD_ENABLED.store(false, Ordering::Release);
    std::mem::take(&mut *COLD_DEQUEUES.lock().expect("cold trace lock"))
}

/// Source end of the mock member connection for per-socket Windows TCP statistics.
#[cfg(windows)]
pub static LOOPBACK_TCP_SOURCE: Mutex<Option<std::net::TcpStream>> = Mutex::new(None);
