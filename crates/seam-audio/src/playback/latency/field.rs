//! Source and device scheduling omitted by the original glass-to-glass replay.
//! Frame indices always refer to the original source samples, including dropped ones.

use super::*;
use crate::capture::{CaptureBacklog, CaptureFrames};

pub(super) struct Schedule {
    pub arrivals: Vec<f64>,
    pub headers: Vec<(u32, u32)>,
    pub encode_at: Vec<f64>,
    pub payloads: Vec<Vec<u8>>,
    pub bytes: usize,
}

pub(super) fn schedule(
    trace: &[TraceFrame],
    mode: Playout,
    period: f64,
    link: Link,
) -> Option<Schedule> {
    if !matches!(mode, Playout::FieldMac | Playout::FieldWindows) {
        return None;
    }
    let epoch = Instant::now();
    let at = |us| epoch + Duration::from_secs_f64(us / 1e6);
    let mut events = Vec::with_capacity(trace.len());
    // A delayed capture wake releases three still-real device buffers together.
    // A Windows timeout at 20 ms can precede the delayed wake.
    for i in 0..trace.len() {
        let phase = i % 743;
        let end = (i + 1) as f64 * period;
        if phase == 331 && mode == Playout::FieldWindows {
            events.push((end + 10_005.0, None, at(end)));
        }
        let delay = (333usize.saturating_sub(phase)).min(2);
        let held = if phase >= 331 { delay } else { 0 };
        events.push((end + held as f64 * period, Some(i), at(i as f64 * period)));
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let mut framer = CaptureFrames::default();
    let mut pcm = [0.0; FRAME_FLOATS];
    let mut captured = Vec::with_capacity(events.len());
    for (delivery, id, start) in events {
        // Track PCM provenance through the live framer. Encode admitted stimuli
        // in order below so omitted frames cannot affect the Opus predictor.
        let chunk = if let Some(i) = id {
            pcm[0] = i as f32;
            &pcm[..]
        } else {
            &[]
        };
        framer.push_timed(
            chunk,
            if id.is_some() { start } else { at(delivery) },
            at(delivery),
            |frame, timing| {
                if let Some(frame) = frame {
                    assert_eq!(timing.first_sample, start, "capture time of frame {id:?}");
                    captured.push((delivery, frame[0] as usize, timing));
                }
                true
            },
        );
    }
    let mut events = captured.into_iter().peekable();
    let mut queue = VecDeque::new();
    let mut backlog = CaptureBacklog::default();
    let mut out = Schedule {
        arrivals: vec![f64::INFINITY; trace.len()],
        headers: vec![(0, 0); trace.len()],
        encode_at: vec![f64::INFINITY; trace.len()],
        payloads: vec![Vec::new(); trace.len()],
        bytes: 0,
    };
    let (pilot, click) = stimuli();
    let mut encoder = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
    let mut wire = [0; MAX_OPUS_PACKET_BYTES];
    let mut free: f64 = 0.0;
    let mut seq = 0;
    let mut max_age: f64 = 0.0;
    let mut skipped = 0;
    let mut next_stall = 75e6;
    while !queue.is_empty() || events.peek().is_some() {
        if queue.is_empty() {
            free = free.max(events.peek().unwrap().0);
        }
        if free >= next_stall {
            free += 10_000.0;
            next_stall = if next_stall < 115e6 {
                next_stall + 5e6
            } else {
                f64::INFINITY
            };
        }
        while let Some((_, index, start)) = events.next_if(|e| e.0 <= free) {
            if queue.len() < crate::capture::QUEUE_FRAMES {
                queue.push_back((index, start));
            }
        }
        let first = queue.pop_front().unwrap();
        let before = queue.len();
        let frame = backlog.select_timed(first, at(free), || queue.pop_front());
        let cut = before - queue.len() + usize::from(frame.is_none());
        skipped += cut;
        let Some((index, timing)) = frame else {
            continue;
        };
        if at(free) < timing.encode_at {
            free = (timing.encode_at - epoch).as_secs_f64() * 1e6;
        }
        let start = timing.first_sample;
        let age = at(free).duration_since(start).as_secs_f64() * 1e6;
        max_age = max_age.max(age);
        let i = index;
        out.encode_at[i] = free;
        let sent = free + trace[i].encode_us;
        let pcm = if i.is_multiple_of(CLICK_EVERY) {
            &click
        } else {
            &pilot
        };
        let n = encoder.encode_frame(pcm, &mut wire).unwrap();
        // During contention the encoder thread gets one runnable slot per capture
        // period. Outside this interval the worker drains at the saved encode cost.
        free += if (75e6..540e6).contains(&free) {
            period
        } else {
            trace[i].encode_us
        };
        if at(sent) >= timing.deadline() {
            skipped += 1;
            continue;
        }
        let ts = start.duration_since(epoch).as_millis() as u32;
        out.bytes += n;
        let arrival = link.arrival(seq, sent + trace[i].net_us);
        if !link.lost(seq) {
            out.arrivals[i] = arrival;
            out.headers[i] = (seq as u32, ts);
            out.payloads[i].extend_from_slice(&wire[..n]);
        }
        seq += 1;
    }
    println!(
        "  source max age {:.2} ms, skipped {skipped}",
        max_age / 1000.0
    );
    assert!(
        max_age <= crate::capture::MAX_CAPTURE_AGE.as_micros() as f64 + 0.01,
        "stale frame entered the network"
    );
    Some(out)
}
