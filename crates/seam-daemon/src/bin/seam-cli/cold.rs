//! First move after idle, correlated with process faults, capture cycles and mock sink growth.

use super::{input_trace, summarize, Duration, Input, MockHandle, Report, Stage};
use anyhow::{ensure, Result};
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Trial {
    idle_ms: u64,
    total_us: u64,
    capture_to_engine_us: u64,
    decode_to_inject_us: u64,
    decode_to_worker_us: u64,
    worker_to_inject_us: u64,
    mock_sink_grew: bool,
    #[cfg(windows)]
    process_faults: u32,
    #[cfg(windows)]
    capture_thread_cycles: u64,
}

#[cfg(windows)]
fn faults() -> Result<u32> {
    use windows_sys::Win32::System::{
        ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    let size = std::mem::size_of_val(&counters) as u32;
    // SAFETY: the pseudo-handle belongs to this process and the buffer covers size bytes.
    ensure!(
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) } != 0,
        "GetProcessMemoryInfo failed"
    );
    Ok(counters.PageFaultCount)
}

#[cfg(windows)]
fn cycles() -> Result<u64> {
    use windows_sys::Win32::System::{
        Threading::GetCurrentThread, WindowsProgramming::QueryThreadCycleTime,
    };
    let mut ticks = 0;
    // SAFETY: this thread's pseudo-handle and the writable output are valid for this call.
    ensure!(
        unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut ticks) } != 0,
        "QueryThreadCycleTime failed"
    );
    Ok(ticks)
}

pub(super) fn measure(source: &MockHandle, target: &MockHandle, count: usize) -> Result<Report> {
    target.clear_injected();
    input_trace::start(count);
    input_trace::start_cold_dequeues(count);
    let mut trials = Vec::with_capacity(count);
    for i in 0..count {
        let idle_ms = [500, 500, 500, 1000, 500, 500, 500, 3000][i % 8];
        let old_capacity = target.injected_capacity();
        std::thread::sleep(Duration::from_millis(idle_ms));
        #[cfg(windows)]
        let before_faults = faults()?;
        #[cfg(windows)]
        let before_cycles = cycles()?;
        input_trace::mark(Stage::Capture, 0);
        ensure!(source.emit(Input::Motion.event(i)), "cold capture rejected");
        #[cfg(windows)]
        let capture_thread_cycles = cycles()? - before_cycles;
        ensure!(
            target.wait_for_injected(Duration::from_secs(2), |events| events.len() > i),
            "cold motion missing"
        );
        trials.push(Trial {
            mock_sink_grew: target.injected_capacity() != old_capacity,
            decode_to_worker_us: 0,
            worker_to_inject_us: 0,
            idle_ms,
            total_us: 0,
            capture_to_engine_us: 0,
            decode_to_inject_us: 0,
            #[cfg(windows)]
            process_faults: faults()?.wrapping_sub(before_faults),
            #[cfg(windows)]
            capture_thread_cycles,
        });
    }
    ensure!(
        Input::Motion.delivered(&target.injected(), count),
        "cold displacement mismatch"
    );
    let marks = input_trace::finish();
    let dequeued = input_trace::finish_cold_dequeues();
    ensure!(
        marks.iter().all(|s| s.len() == count) && dequeued.len() == count,
        "unmatched cold trace"
    );
    for (i, trial) in trials.iter_mut().enumerate() {
        let capture = marks[Stage::Capture as usize][i].1;
        let inject = marks[Stage::Inject as usize][i].1;
        trial.total_us = (inject - capture).as_micros() as u64;
        trial.capture_to_engine_us =
            (marks[Stage::Engine as usize][i].1 - capture).as_micros() as u64;
        trial.decode_to_worker_us =
            (dequeued[i] - marks[Stage::Decode as usize][i].1).as_micros() as u64;
        trial.worker_to_inject_us = (inject - dequeued[i]).as_micros() as u64;
        trial.decode_to_inject_us =
            (inject - marks[Stage::Decode as usize][i].1).as_micros() as u64;
    }
    let mut report = summarize(
        "cold_motion",
        marks,
        Input::Motion,
        count,
        Duration::from_millis(500),
        1,
    )?;
    report.cold_trials = trials;
    Ok(report)
}
