//! Capture timestamps denote the first sample pair, on this machine's monotonic clock.
use std::time::{Duration, Instant};

use crate::{CHANNELS, FRAME_FLOATS, FRAME_MS, SAMPLE_RATE};

pub type TimedCaptureCallback = Box<dyn FnMut(&[f32], Instant) + Send + 'static>;
pub(crate) fn with_pcm_only(mut callback: crate::CaptureCallback) -> TimedCaptureCallback {
    Box::new(move |pcm, _| {
        if !pcm.is_empty() {
            callback(pcm);
        }
    })
}
pub const QUEUE_FRAMES: usize = 32;
pub const MAX_CAPTURE_AGE: Duration = Duration::from_millis(40);
const FRAME: Duration = Duration::from_millis(FRAME_MS as u64);

#[derive(Clone, Copy)]
pub struct CaptureTiming {
    pub first_sample: Instant,
    pub encode_at: Instant,
    service_start: Instant,
}

impl CaptureTiming {
    pub fn deadline(self) -> Instant {
        self.service_start + MAX_CAPTURE_AGE
    }
}

pub fn sample_duration(floats: usize) -> Duration {
    Duration::from_secs_f64(floats as f64 / (f64::from(SAMPLE_RATE) * CHANNELS as f64))
}

/// Keep a missing or frozen driver reading on the same timeline as the last
/// usable one. Detect repetition before clock conversion introduces read jitter.
#[derive(Default)]
#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
pub(crate) struct DeviceClock {
    last_ticks: Option<u64>,
    last_lag: Duration,
}

#[cfg_attr(not(any(windows, target_os = "macos", test)), allow(dead_code))]
impl DeviceClock {
    pub fn first_sample(
        &mut self,
        now: Instant,
        reading: Option<(u64, Duration)>,
        floats: usize,
    ) -> Instant {
        let duration = sample_duration(floats);
        let age = match reading {
            // Several seconds can be genuine driver backlog after a missed wake.
            Some((ticks, age))
                if ticks != 0
                    && Some(ticks) != self.last_ticks
                    && age < Duration::from_secs(24 * 60 * 60) =>
            {
                self.last_ticks = Some(ticks);
                self.last_lag = age.saturating_sub(duration);
                age
            }
            _ => duration + self.last_lag,
        };
        now.checked_sub(age).unwrap_or(now)
    }
}

/// A stale head means the worker missed its service window. Skip toward live
/// audio in one pass. Reading at most the queue capacity bounds work even under overload.
#[derive(Default)]
pub struct CaptureBacklog {
    late_since: Option<Instant>,
}

impl CaptureBacklog {
    pub fn select_timed<T>(
        &mut self,
        first: (T, CaptureTiming),
        now: Instant,
        mut next: impl FnMut() -> Option<(T, CaptureTiming)>,
    ) -> Option<(T, CaptureTiming)> {
        let date = |item: (T, CaptureTiming)| {
            let start = item.1.service_start;
            (item, start)
        };
        self.select_frame(date(first), now, || next().map(date))
            .map(|(item, _)| item)
    }

    pub fn select_frame<T>(
        &mut self,
        first: (T, Instant),
        now: Instant,
        mut next: impl FnMut() -> Option<(T, Instant)>,
    ) -> Option<(T, Instant)> {
        let age = now.saturating_duration_since(first.1);
        let floor = FRAME * 2 + Duration::from_millis(1);
        // A coalesced wake can deliver three packets at once. Retain one waiting
        // packet when catching up so a second coalesced wake can still feed TX.
        if age <= floor + FRAME {
            self.late_since = None;
            return Some(first);
        }
        let since = *self.late_since.get_or_insert(now);
        // Leave half a codec frame for encoding, AF41 dispatch and scheduler jitter.
        if age <= MAX_CAPTURE_AGE - FRAME / 2
            && now.saturating_duration_since(since) < Duration::from_millis(500)
        {
            return Some(first);
        }
        let mut frame = first;
        for _ in 0..QUEUE_FRAMES {
            let Some(newer) = next() else { break };
            frame = newer;
            if now.saturating_duration_since(frame.1) <= floor {
                break;
            }
        }
        (now.saturating_duration_since(frame.1) <= MAX_CAPTURE_AGE).then_some(frame)
    }
}

/// Assemble arbitrary device chunks without retimestamping queued or partial frames.
pub struct CaptureFrames {
    frame: [f32; FRAME_FLOATS],
    filled: usize,
    start: Instant,
    last_end: Option<Instant>,
    last_device: Option<Instant>,
    device_lag: crate::deadlines::DelayFloor,
    pacing_period: Duration,
}

impl Default for CaptureFrames {
    fn default() -> Self {
        Self {
            frame: [0.0; FRAME_FLOATS],
            filled: 0,
            start: Instant::now(),
            last_end: None,
            last_device: None,
            device_lag: crate::deadlines::DelayFloor::from_zero(),
            pacing_period: Duration::ZERO,
        }
    }
}

impl CaptureFrames {
    /// Date each packet on the sample clock. Observe device lag before the
    /// encoder FIFO, so a stalled worker cannot raise its own deadline.
    pub fn push_timed(
        &mut self,
        pcm: &[f32],
        device: Instant,
        delivered: Instant,
        mut emit: impl FnMut(Option<&[f32; FRAME_FLOATS]>, CaptureTiming) -> bool,
    ) {
        if pcm.is_empty() {
            self.push(pcm, delivered, |frame, first_sample| {
                emit(
                    frame,
                    CaptureTiming {
                        first_sample,
                        encode_at: delivered,
                        service_start: delivered - FRAME,
                    },
                )
            });
            return;
        }
        let duration = sample_duration(pcm.len());
        let repeated = self
            .last_device
            .replace(device)
            .is_some_and(|last| last == device);
        let device_end = device + duration;
        let end = if repeated
            || device_end.saturating_duration_since(delivered) > Duration::from_millis(1)
        {
            delivered
        } else {
            device_end
        };
        let floor = self
            .device_lag
            .observe(delivered.saturating_duration_since(end), delivered);
        // Sub-millisecond differences are ordinary clock and sample-rate rounding.
        let end = if floor >= Duration::from_millis(1) {
            end + floor
        } else {
            end
        };
        // A callback can alternate sizes. Reduce the pacing period by at most
        // 1/8 of the new media duration, so a short batch behind a long one
        // has a service slot and the reserve drains after a format change.
        self.pacing_period = duration.max(self.pacing_period.saturating_sub(duration / 8));
        let period = self.pacing_period;
        self.push(pcm, end - duration, |frame, first_sample| {
            // Long callbacks would release up to nine packets into the jitter
            // buffer at once. Send these at sample cadence, allowing one frame
            // for the partial packet that straddles consecutive callbacks.
            let (service_start, encode_at) = if period > FRAME * 2 {
                let start = first_sample + period;
                (start, start + FRAME)
            } else {
                (end - FRAME, delivered)
            };
            emit(
                frame,
                CaptureTiming {
                    first_sample,
                    encode_at,
                    service_start,
                },
            )
        });
    }

    /// Empty chunks are idle polls. Emit a single DTX marker after the ordinary
    /// hangover. A delayed wake containing real samples creates no synthetic audio.
    pub fn push(
        &mut self,
        mut pcm: &[f32],
        mut start: Instant,
        mut emit: impl FnMut(Option<&[f32; FRAME_FLOATS]>, Instant) -> bool,
    ) {
        if pcm.is_empty() {
            let hangover = FRAME * (crate::silence::DEFAULT_HANGOVER_FRAMES + 1);
            if self
                .last_end
                .is_some_and(|end| start.saturating_duration_since(end) >= hangover)
                && emit(None, start)
            {
                self.last_end = None;
                self.filled = 0;
            }
            return;
        }
        // A clock jump in either direction separates two physical chunks.
        // A partial frame must not lend its timestamp to unrelated samples.
        if self.last_end.is_some_and(|end| {
            start.saturating_duration_since(end) > FRAME
                || end.saturating_duration_since(start) > FRAME
        }) {
            self.filled = 0;
        }
        self.last_end = Some(start + sample_duration(pcm.len()));
        while !pcm.is_empty() {
            if self.filled == 0 {
                self.start = start;
            }
            let take = (FRAME_FLOATS - self.filled).min(pcm.len());
            self.frame[self.filled..self.filled + take].copy_from_slice(&pcm[..take]);
            self.filled += take;
            pcm = &pcm[take..];
            start += sample_duration(take);
            if self.filled == FRAME_FLOATS {
                emit(Some(&self.frame), self.start);
                self.filled = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustained_deadline_capture_delivers_whole_device_batches() {
        let epoch = Instant::now() + Duration::from_secs(1);
        for pairs in [480, 1024, 2048, 4096] {
            for offset_ms in [-200_i64, -50, 0, 50, 200] {
                let mut framer = CaptureFrames::default();
                let mut backlog = CaptureBacklog::default();
                let pcm = vec![0.2; pairs * CHANNELS];
                let chunk = sample_duration(pcm.len());
                let mut dropped = 0;
                for i in 0..200 {
                    let start = epoch + chunk * i;
                    let delivered = start + chunk;
                    let offset = Duration::from_millis(offset_ms.unsigned_abs());
                    let device = if offset_ms < 0 {
                        start + offset
                    } else {
                        start - offset
                    };
                    let mut queue = std::collections::VecDeque::new();
                    framer.push_timed(&pcm, device, delivered, |_, timing| {
                        queue.push_back(((), timing));
                        true
                    });
                    let expected = queue.len();
                    let mut sent = 0;
                    while let Some(first) = queue.pop_front() {
                        let now = delivered.max(first.1.encode_at);
                        if backlog
                            .select_timed(first, now, || queue.pop_front())
                            .is_some_and(|(_, timing)| {
                                now + Duration::from_millis(2) < timing.deadline()
                            })
                        {
                            sent += 1;
                        }
                    }
                    if chunk * i >= Duration::from_secs(1) {
                        dropped += expected - sent;
                    }
                }
                assert_eq!(dropped, 0, "{pairs} pairs, {offset_ms} ms device lag");
            }
        }
    }

    #[test]
    fn intermittent_timestamp_errors_do_not_erase_a_calibrated_device_lag() {
        let epoch = Instant::now() + Duration::from_secs(1);
        let mut clock = DeviceClock::default();
        let mut framer = CaptureFrames::default();
        let mut backlog = CaptureBacklog::default();
        let block = [0.25; FRAME_FLOATS];
        for i in 0..200 {
            let now = epoch + FRAME * i;
            let ticks = u64::from(i) + 1;
            let reading = match i % 10 {
                8 => None,
                9 => Some((ticks - 2, Duration::from_micros(230_003))),
                _ => Some((ticks, Duration::from_millis(210))),
            };
            let start = clock.first_sample(now, reading, block.len());
            framer.push_timed(&block, start, now, |_, timing| {
                if i >= 100 {
                    assert!(
                        backlog.select_timed(((), timing), now, || None).is_some(),
                        "frame {i}"
                    );
                }
                true
            });
        }
    }

    #[test]
    fn device_changes_and_bad_host_times_cannot_forgive_an_encoder_stall() {
        let epoch = Instant::now() + Duration::from_secs(5);
        let mut framer = CaptureFrames::default();
        let mut backlog = CaptureBacklog::default();
        let mut delivered = epoch;
        for (pairs, lag) in [(480, 0), (4096, 200), (1024, 50), (2048, 0)] {
            let pcm = vec![0.2; pairs * CHANNELS];
            let chunk = sample_duration(pcm.len());
            let changed = delivered;
            for _ in 0..140 {
                delivered += chunk;
                framer.push_timed(
                    &pcm,
                    delivered - chunk - Duration::from_millis(lag),
                    delivered,
                    |_, timing| {
                        let now = delivered.max(timing.encode_at);
                        if delivered - changed >= Duration::from_secs(1) {
                            assert!(backlog.select_timed(((), timing), now, || None).is_some());
                        }
                        // Even an arbitrarily high calibrated device floor cannot
                        // renew the local deadline after the worker stalls.
                        assert!(backlog
                            .select_timed(((), timing), now + MAX_CAPTURE_AGE, || None)
                            .is_none());
                        true
                    },
                );
            }
        }
        let block = [0.2; FRAME_FLOATS];
        let old = delivered - Duration::from_secs(3);
        framer.push_timed(&block, old, delivered, |_, timing| {
            assert!(backlog
                .select_timed(((), timing), delivered, || None)
                .is_none());
            true
        });
        // A frozen driver stamp falls back to the local chunk clock. So do an
        // absent/zero host-time field and an unrepresentable driver-clock age.
        delivered += FRAME;
        framer.push_timed(&block, old, delivered, |_, timing| {
            assert_eq!(timing.first_sample, delivered - FRAME);
            assert!(backlog
                .select_timed(((), timing), delivered, || None)
                .is_some());
            true
        });
        let mut clock = DeviceClock::default();
        for reading in [
            None,
            Some((0, Duration::from_secs(10))),
            Some((1, Duration::MAX)),
        ] {
            assert_eq!(
                clock.first_sample(delivered, reading, block.len()),
                delivered - FRAME
            );
        }
    }

    #[test]
    fn timeout_then_late_real_packets_preserve_media_time_and_true_idle_ends_once() {
        let epoch = Instant::now();
        let mut framer = CaptureFrames::default();
        let block = [0.1; FRAME_FLOATS];
        let mut frames = Vec::new();
        let mut record = |pcm: Option<&[f32; FRAME_FLOATS]>, t: Instant| {
            frames.push((pcm.is_some(), (t - epoch).as_millis()));
            true
        };
        framer.push(&block, epoch, &mut record);
        framer.push(&[], epoch + 3 * FRAME, &mut record);
        framer.push(&block[..480], epoch + FRAME, &mut record);
        framer.push(&block[480..], epoch + FRAME + FRAME / 2, &mut record);
        framer.push(&block, epoch + 2 * FRAME, &mut record);
        for i in 4..30 {
            framer.push(&[], epoch + FRAME * i, &mut record);
        }
        assert_eq!(frames, [(true, 0), (true, 10), (true, 20), (false, 190)]);
    }

    #[test]
    fn pause_control_drains_a_saturated_sender_fifo() {
        let epoch = Instant::now();
        for live in [false, true] {
            let mut backlog = CaptureBacklog::default();
            let mut queue = std::collections::VecDeque::new();
            let mut ages = [Duration::ZERO; 3];
            // A missed 10 ms service slot every 5 seconds during the second minute.
            // Continue serving at the source cadence. Then let capture go idle for 3 s.
            for i in 0..60_000 {
                let now = epoch + FRAME * i;
                if !(30_000..30_300).contains(&i) {
                    queue.push_back((i, now));
                }
                if (7500..12_000).contains(&i) && i % 500 == 0 {
                    continue;
                }
                let Some(first) = queue.pop_front() else {
                    continue;
                };
                let sent = now + FRAME;
                let frame = if live {
                    backlog.select_frame(first, sent, || queue.pop_front())
                } else {
                    Some(first)
                };
                if let Some((_, capture)) = frame {
                    if let Some(slot) = [6000, 29_999, 30_300].iter().position(|j| *j == i) {
                        ages[slot] = sent - capture;
                    }
                }
            }
            assert_eq!(ages[0], FRAME);
            assert_eq!(ages[2], FRAME);
            if live {
                assert!(ages[1] <= FRAME * 3 + Duration::from_millis(1));
            } else {
                assert_eq!(ages[1], FRAME * 10);
            }
        }
    }

    #[test]
    fn ten_minutes_of_late_sender_slots_bound_the_age_of_every_admitted_frame() {
        let epoch = Instant::now();
        let mut queue = std::collections::VecDeque::new();
        let mut backlog = CaptureBacklog::default();
        let mut max_age = Duration::ZERO;
        for i in 0..60_000 {
            let t = epoch + FRAME * i;
            if queue.len() < QUEUE_FRAMES {
                queue.push_back((i, t));
            }
            if i >= 7500 && i % 407 == 0 {
                continue;
            }
            let now = t + FRAME;
            let first = queue.pop_front().unwrap();
            if let Some((_, start)) = backlog.select_frame(first, now, || queue.pop_front()) {
                max_age = max_age.max(now - start);
            }
        }
        assert!(
            max_age <= MAX_CAPTURE_AGE,
            "oldest delivered frame {max_age:?}"
        );
    }
}
