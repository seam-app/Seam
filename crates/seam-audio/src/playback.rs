//! Cross-platform audio playback to the OS default output device using `cpal`, automatically
//! following default output device changes (e.g. speakers â†” headphones â†” AirPods).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

// Linux is built without `cpal`: its output is the sound server's own stream (see `linux`),
// and `cpal` there would only add ALSA to what the program links and its packages require.
#[cfg(not(target_os = "linux"))]
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
#[cfg(not(target_os = "linux"))]
use cpal::{
    BufferSize, Device, FromSample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedBufferSize,
};

use crate::deadlines::Deadlines;
use crate::resample::StereoResampler;
use crate::{AudioError, PlaybackStream, FRAME_FLOATS, FRAME_MS, SAMPLE_RATE};

#[cfg(test)]
pub(crate) mod latency;
#[cfg(target_os = "linux")]
mod linux;

/// Maximum queued 48 kHz stereo floats in the playback ring (~80 ms).
const MAX_RING_FLOATS: usize = FRAME_FLOATS * 8;

/// Interval for checking whether the OS default output device changed.
const DEVICE_POLL_INTERVAL: Duration = Duration::from_secs(1);

struct PlaybackRing {
    pcm: VecDeque<f32>,
    // Remaining interleaved floats and their latest handoff time, in FIFO order.
    deadlines: Deadlines,
    expired_pairs: u64,
    last_write: Option<Instant>,
    converted_pairs: usize,
    request_pairs: usize,
    reserve_periods: u64,
    last_stall: Option<Instant>,
    discontinuity: Option<Instant>,
    lookahead_pairs: usize,
    advance: usize,
    /// Predicted end of the last device request, including converted PCM awaiting output.
    device_tail: Option<Instant>,
}

impl PlaybackRing {
    fn new() -> Self {
        Self {
            pcm: VecDeque::with_capacity(MAX_RING_FLOATS),
            deadlines: Deadlines::default(),
            expired_pairs: 0,
            last_write: None,
            converted_pairs: 0,
            request_pairs: crate::FRAME_SAMPLES,
            reserve_periods: 0,
            last_stall: None,
            discontinuity: None,
            lookahead_pairs: 0,
            advance: 0,
            device_tail: None,
        }
    }

    fn buffered_pairs(&self) -> usize {
        (self.pcm.len() / 2).saturating_sub(self.advance) + self.converted_pairs
    }

    // The mixer writes whole 10 ms frames even on devices with shorter callbacks.
    // Keep a full mixer frame in reserve, plus periods lost to observed late writes.
    fn spare(&self, out_rate: u32) -> usize {
        let reserve = (1 + self.reserve_periods) as usize * FRAME_FLOATS;
        (self.pcm.len().saturating_sub(reserve) as u64 / 2 * u64::from(out_rate)
            / u64::from(SAMPLE_RATE)) as usize
    }

    fn push_mixed(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        lookahead_pairs: usize,
        recover: bool,
        started: Instant,
        now: Instant,
        deadline: Instant,
    ) -> f64 {
        self.lookahead_pairs = lookahead_pairs;
        if recover {
            // The writer can recover even when the device has stopped calling back.
            // Leave the already audible prefix and converted samples untouched.
            let skip = self
                .buffered_pairs()
                .saturating_sub(crate::BUFFER_TARGET / 2);
            let audible = (self.pcm.len() / 2).saturating_sub(self.advance);
            let skip = skip.min(audible.saturating_sub(64));
            if skip > 0 {
                let keep = self.pcm.len() - skip * 2;
                let pcm = &mut self.pcm.make_contiguous()[self.advance * 2..];
                let cut = splice_stereo(pcm, audible - skip, skip, 64);
                self.pcm.truncate(keep);
                self.deadlines
                    .splice((self.advance + cut) * 2, skip * 2, 128);
                self.discontinuity = Some(now);
            }
        }
        if now.saturating_duration_since(started) > Duration::from_millis(FRAME_MS as u64) {
            self.last_stall = Some(now);
        }
        self.push_before(pcm, now, deadline)
    }

    /// Queue the block and estimate when its first pair reaches the endpoint.
    #[cfg(test)]
    fn push(&mut self, pcm: &[f32; FRAME_FLOATS], now: Instant) -> f64 {
        self.push_before(pcm, now, now + Duration::from_millis(150))
    }

    fn expire(&mut self, now: Instant) {
        let expired = self.deadlines.expired_prefix(now);
        if expired > 0 {
            self.expired_pairs += (expired / 2) as u64;
            self.deadlines.take(expired, None);
            self.pcm.drain(..expired);
            self.advance = self.advance.saturating_sub(expired / 2);
            self.discontinuity = Some(now);
        }
    }

    fn push_before(&mut self, pcm: &[f32; FRAME_FLOATS], now: Instant, deadline: Instant) -> f64 {
        let period = Duration::from_millis(FRAME_MS as u64);
        if let Some(previous) = self.last_write.replace(now) {
            let gap = now.saturating_duration_since(previous);
            if gap >= Duration::from_millis(250) {
                self.reserve_periods = 0;
                self.discontinuity = Some(now);
                self.last_stall = None;
            } else if gap > period + Duration::from_millis(1) {
                // Keep headroom for an observed late mixer write. A subsequent pause of
                // the same size should not need more short callbacks to refill the ring.
                let periods = (gap - period).as_micros().div_ceil(period.as_micros()) as u64;
                self.reserve_periods = self.reserve_periods.max(periods);
            }
        }
        while self.pcm.len() + FRAME_FLOATS > MAX_RING_FLOATS {
            let drop = FRAME_FLOATS.min(self.pcm.len());
            self.deadlines.take(drop, None);
            self.pcm.drain(..drop);
            self.discontinuity = Some(now);
            self.advance = self.advance.saturating_sub(drop / 2);
        }
        let queued = (self.pcm.len() / 2).saturating_sub(self.advance);
        self.pcm.extend(pcm);
        self.deadlines.push(FRAME_FLOATS, deadline);
        self.device_tail.map_or(0.0, |at| {
            at.saturating_duration_since(now).as_secs_f64() * 1000.0
        }) + queued as f64 * 1000.0 / f64::from(SAMPLE_RATE)
    }
}

type SharedRing = Arc<Mutex<PlaybackRing>>;

/// Active output playback handle: a `cpal` stream, or on Linux a stream of the sound server
/// (see `linux`).
pub struct CpalPlayback {
    ring: SharedRing,
    latency_ms: f64,
    fifo_latency_ms: f64,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl CpalPlayback {
    #[cfg(target_os = "linux")]
    pub fn start() -> Result<Box<dyn PlaybackStream>, AudioError> {
        linux::start()
    }

    #[cfg(not(target_os = "linux"))]
    pub fn start() -> Result<Box<dyn PlaybackStream>, AudioError> {
        let host = cpal::default_host();
        // Verify a default output device exists right now.
        let initial_device = host.default_output_device().ok_or(AudioError::NoDevice)?;
        let initial_name = device_key(&initial_device);

        let ring = Arc::new(Mutex::new(PlaybackRing::new()));
        let stop = Arc::new(AtomicBool::new(false));

        let ring_w = Arc::clone(&ring);
        let stop_w = Arc::clone(&stop);

        // Spawn a lightweight supervisor thread that owns the `!Send` cpal `Stream` and rebuilds
        // it seamlessly whenever the OS default output device changes or errors.
        let (init_tx, init_rx) = flume::bounded::<Result<(), AudioError>>(1);
        let worker = std::thread::Builder::new()
            .name("seam-audio-play".into())
            .spawn(move || {
                let device_lost = Arc::new(AtomicBool::new(false));
                let mut current_name = initial_name;
                let mut stream = match build_output_stream(
                    &initial_device,
                    Arc::clone(&ring_w),
                    Arc::clone(&device_lost),
                ) {
                    Ok(s) => {
                        let _ = init_tx.send(Ok(()));
                        Some(s)
                    }
                    Err(err) => {
                        let _ = init_tx.send(Err(err));
                        return;
                    }
                };

                while !stop_w.load(Ordering::Acquire) {
                    std::thread::park_timeout(DEVICE_POLL_INTERVAL);
                    if stop_w.load(Ordering::Acquire) {
                        break;
                    }

                    let lost = device_lost.swap(false, Ordering::AcqRel);
                    let host = cpal::default_host();
                    let next_dev = host.default_output_device();
                    let next_name = next_dev.as_ref().map(device_key).unwrap_or_default();

                    if lost || next_name != current_name || (stream.is_none() && next_dev.is_some())
                    {
                        tracing::info!(
                            lost,
                            "audio output device changed; switching playback stream"
                        );
                        drop(stream.take());
                        *ring_w.lock().unwrap_or_else(|e| e.into_inner()) = PlaybackRing::new();
                        current_name = next_name;
                        if let Some(dev) = next_dev {
                            match build_output_stream(
                                &dev,
                                Arc::clone(&ring_w),
                                Arc::clone(&device_lost),
                            ) {
                                Ok(s) => stream = Some(s),
                                Err(err) => {
                                    tracing::warn!(
                                        error = %err,
                                        "failed to reopen audio output stream on new default device"
                                    );
                                }
                            }
                        }
                    }
                }
                drop(stream);
            })
            .map_err(|e| AudioError::Backend(format!("failed to spawn playback thread: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Box::new(Self {
                ring,
                latency_ms: 0.0,
                fifo_latency_ms: 0.0,
                stop,
                worker: Some(worker),
            })),
            Ok(Err(err)) => {
                let _ = worker.join();
                Err(err)
            }
            Err(_) => {
                let _ = worker.join();
                Err(AudioError::Backend(
                    "audio playback thread exited during initialization".into(),
                ))
            }
        }
    }
}

impl PlaybackStream for CpalPlayback {
    fn write_frame(&mut self, pcm: &[f32; FRAME_FLOATS]) -> Result<(), AudioError> {
        self.write_ahead(pcm, false)
    }

    fn write_ahead(&mut self, pcm: &[f32; FRAME_FLOATS], regular: bool) -> Result<(), AudioError> {
        self.write_mixed(pcm, regular, false, Instant::now())
    }

    fn write_mixed(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        regular: bool,
        recover: bool,
        started: Instant,
    ) -> Result<(), AudioError> {
        self.write_with_lookahead(
            pcm,
            usize::from(regular) * crate::PLAYBACK_ADVANCE,
            recover,
            started,
        )
    }

    fn write_with_lookahead(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        lookahead_pairs: usize,
        recover: bool,
        started: Instant,
    ) -> Result<(), AudioError> {
        self.write_before(
            pcm,
            lookahead_pairs,
            recover,
            started,
            started + Duration::from_millis(150),
        )
    }

    fn write_before(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        lookahead_pairs: usize,
        recover: bool,
        started: Instant,
        deadline: Instant,
    ) -> Result<(), AudioError> {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if now < deadline {
            self.latency_ms =
                ring.push_mixed(pcm, lookahead_pairs, recover, started, now, deadline);
            let lead_ms = ring.device_tail.map_or(0.0, |t| {
                t.saturating_duration_since(now).as_secs_f64() * 1000.0
            });
            self.fifo_latency_ms = self.latency_ms - lead_ms;
        }
        Ok(())
    }

    fn buffered_pairs(&self) -> usize {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .buffered_pairs()
    }

    fn buffer_status(&self) -> (usize, usize) {
        let ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        (ring.buffered_pairs(), ring.request_pairs)
    }

    fn fifo_latency_ms(&self) -> f64 {
        self.fifo_latency_ms
    }

    fn expired_pairs(&self) -> u64 {
        self.ring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expired_pairs
    }

    fn latency_ms(&self) -> f64 {
        self.latency_ms
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(w) = self.worker.take() {
            w.thread().unpark();
            let _ = w.join();
        }
    }
}

impl Drop for CpalPlayback {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(not(target_os = "linux"))]
fn device_key(dev: &Device) -> String {
    dev.id().map(|id| id.to_string()).unwrap_or_default()
}

#[cfg(not(target_os = "linux"))]
fn build_output_stream(
    device: &Device,
    ring: SharedRing,
    device_lost: Arc<AtomicBool>,
) -> Result<Stream, AudioError> {
    let supported = device
        .default_output_config()
        .map_err(|e| AudioError::Backend(format!("default_output_config failed: {e}")))?;
    let build = match supported.sample_format() {
        SampleFormat::F32 => build_typed_output::<f32>,
        SampleFormat::F64 => build_typed_output::<f64>,
        SampleFormat::I8 => build_typed_output::<i8>,
        SampleFormat::I16 => build_typed_output::<i16>,
        SampleFormat::I24 => build_typed_output::<cpal::I24>,
        SampleFormat::I32 => build_typed_output::<i32>,
        SampleFormat::I64 => build_typed_output::<i64>,
        SampleFormat::U8 => build_typed_output::<u8>,
        SampleFormat::U16 => build_typed_output::<u16>,
        SampleFormat::U24 => build_typed_output::<cpal::U24>,
        SampleFormat::U32 => build_typed_output::<u32>,
        SampleFormat::U64 => build_typed_output::<u64>,
        other => {
            return Err(AudioError::Backend(format!(
                "unsupported output sample format: {other:?}"
            )))
        }
    };
    let config: StreamConfig = supported.into();
    // Core Audio hands out 512 frames per callback unless asked. That beats against the
    // 10 ms mixer period, so the FIFO must hold more and still runs short more often
    // (simulated). WASAPI shared mode already works in 10 ms periods and is left alone.
    let period = cfg!(target_os = "macos")
        .then(|| mixer_period_frames(config.sample_rate, supported.buffer_size()))
        .flatten();
    if let Some(frames) = period {
        let fixed = StreamConfig {
            buffer_size: BufferSize::Fixed(frames),
            ..config
        };
        match build(device, fixed, Arc::clone(&ring), Arc::clone(&device_lost)) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                tracing::warn!(frames, error = %err, "10 ms output buffer refused; using the device default");
            }
        }
    }
    build(device, config, ring, device_lost)
}

/// Device frames in one 10 ms mixer period, if the device can deliver exactly that.
#[cfg(not(target_os = "linux"))]
fn mixer_period_frames(rate: u32, supported: &SupportedBufferSize) -> Option<u32> {
    let frames = rate / (1000 / FRAME_MS as u32);
    let exact = rate.is_multiple_of(1000 / FRAME_MS as u32);
    match *supported {
        SupportedBufferSize::Range { min, max } if exact && (min..=max).contains(&frames) => {
            Some(frames)
        }
        _ => None,
    }
}

#[cfg(not(target_os = "linux"))]
fn build_typed_output<T: SizedSample + FromSample<f32>>(
    device: &Device,
    config: StreamConfig,
    ring: SharedRing,
    device_lost: Arc<AtomicBool>,
) -> Result<Stream, AudioError> {
    let out_channels = config.channels as usize;
    let out_rate = config.sample_rate;

    let err_flag = Arc::clone(&device_lost);
    let err_fn = move |err| {
        tracing::warn!(error = %err, "cpal output stream error");
        err_flag.store(true, Ordering::Release);
    };

    let mut pull_stereo = timed_output_reader(ring, out_rate);
    let mut stereo_scratch = Vec::with_capacity(FRAME_FLOATS * 2);

    let stream = device
        .build_output_stream(
            config,
            move |data: &mut [T], info| {
                #[cfg(windows)]
                crate::scheduling::prioritize_audio_thread();
                let now = Instant::now();
                let ts = info.timestamp();
                let frames = data.len() / out_channels;
                let lead = ts.playback.saturating_duration_since(ts.callback);
                let end = now.checked_add(
                    lead + Duration::from_secs_f64(frames as f64 / f64::from(out_rate)),
                );
                pull_stereo(frames, &mut stereo_scratch, end, now);
                for (dst, stereo) in data
                    .chunks_exact_mut(out_channels)
                    .zip(stereo_scratch.as_chunks::<2>().0)
                {
                    let [l, r] = *stereo;
                    if out_channels == 1 {
                        dst[0] = T::from_sample((l + r) * 0.5);
                    } else {
                        dst[0] = T::from_sample(l);
                        dst[1] = T::from_sample(r);
                        dst[2..].fill(T::EQUILIBRIUM);
                    }
                }
            },
            err_fn,
            None,
        )
        .map_err(|e| AudioError::Backend(format!("build_output_stream failed: {e}")))?;

    tracing::debug!(out_rate, buffer_frames = ?stream.buffer_size(), "cpal output buffer");
    stream
        .play()
        .map_err(|e| AudioError::Backend(format!("output stream play failed: {e}")))?;
    Ok(stream)
}

/// Return the number of stereo frames read before underrun padding.
#[cfg(test)]
fn output_reader(ring: SharedRing, out_rate: u32) -> impl FnMut(usize, &mut Vec<f32>) -> usize {
    let mut read = timed_output_reader(ring, out_rate);
    move |frames, dst| read(frames, dst, None, Instant::now())
}

fn timed_output_reader(
    ring: SharedRing,
    out_rate: u32,
) -> impl FnMut(usize, &mut Vec<f32>, Option<Instant>, Instant) -> usize {
    // A rebuilt stream gets its own callback clock and starts at the nominal cursor.
    {
        let mut fifo = ring.lock().unwrap_or_else(|e| e.into_inner());
        fifo.advance = 0;
        fifo.converted_pairs = 0;
        fifo.device_tail = None;
    }
    let mut read = stereo_reader(Arc::clone(&ring), out_rate);
    let mut extra_pcm = Vec::with_capacity(256);
    const REARM_PAIRS: usize = FRAME_FLOATS;
    let mut cooldown: usize = 0;
    let mut last_pair = [0.0; 2];
    let mut fade = 0;
    let mut minimum_lead = crate::deadlines::DelayFloor::default();
    move |frames, dst, end: Option<Instant>, now: Instant| {
        // Charge growth in the driver queue and the whole request against the
        // deadline. A device's fixed output lead is outside software control.
        let handoff = end.map_or(now, |tail| {
            let request = Duration::from_secs_f64(frames as f64 / f64::from(out_rate));
            let lead = tail.saturating_duration_since(now).saturating_sub(request);
            let floor = minimum_lead.observe(lead, now);
            tail.checked_sub(floor).unwrap_or(now).max(now)
        });
        let (read_frames, spare) = read(frames, dst, end, false, handoff);
        let budget = spare.min(frames / 4).min(128);
        let skip = if budget > 0 && read_frames == frames {
            let extra = splice_length(dst, budget);
            let (skip, _) = read(extra, &mut extra_pcm, end, true, handoff);
            dst.extend_from_slice(&extra_pcm[..skip * 2]);
            skip
        } else {
            0
        };
        let block = frames + skip;
        if out_rate == SAMPLE_RATE && frames > 0 {
            // Peek the audible prefix without draining it. A late write can still
            // use the physical reserve, including on a partial device request.
            let mut fifo = ring.lock().unwrap_or_else(|e| e.into_inner());
            let advance = fifo.advance;
            if cooldown > 0 {
                cooldown = if fifo.pcm.len() >= FRAME_FLOATS {
                    cooldown.saturating_sub(read_frames)
                } else {
                    REARM_PAIRS
                };
            }
            let start = advance == 0
                && fifo.lookahead_pairs > 0
                && cooldown == 0
                && frames == FRAME_FLOATS / 2
                && fifo.pcm.len() >= FRAME_FLOATS;
            let carry = advance > 0 && fifo.pcm.len() >= advance * 2;
            // Two prefetched periods can cover a skewed source's reorder deadline.
            // Only borrow decoded pairs. Leave a third of the remaining PCM so
            // even a missed write has an unheard tail to stretch on the next read.
            let queued = fifo.pcm.len() / 2;
            let reserve = queued * 2 / 3;
            let extended = (advance > crate::PLAYBACK_ADVANCE
                || fifo.lookahead_pairs > crate::PLAYBACK_ADVANCE
                    && (advance > 0 || start && queued >= 2 * crate::FRAME_SAMPLES))
                && block + reserve >= advance;
            if read_frames == frames && (extended || start || carry) {
                let next = if extended {
                    let step = frames / 8;
                    fifo.lookahead_pairs
                        .clamp(advance.saturating_sub(step), advance + step)
                        .min(reserve)
                } else if start {
                    splice_length(dst, crate::PLAYBACK_ADVANCE)
                } else {
                    advance
                };
                dst.extend(fifo.pcm.iter().take(next * 2));
                fifo.advance = next;
                drop(fifo);
                render_lookahead(dst, block, advance, next, last_pair);
            } else if advance > 0 {
                fifo.advance = 0;
                drop(fifo);
                if block >= 2 * advance {
                    return_advance(dst, block, advance);
                } else {
                    // A device can change its request size mid-stream. A tiny request
                    // has no room for a matching window. Fade across requests instead.
                    fade = 64;
                }
                cooldown = REARM_PAIRS;
            }
            if fade > 0 {
                for pair in dst.as_chunks_mut::<2>().0.iter_mut().take(fade) {
                    let gain = fade as f32 / 64.0;
                    for ch in 0..2 {
                        pair[ch] += (last_pair[ch] - pair[ch]) * gain;
                    }
                    fade -= 1;
                }
            }
            if fade == 0 {
                last_pair.copy_from_slice(&dst[dst.len() - 2..]);
            }
        }
        if skip > 0 {
            compress_stereo(dst, frames, skip);
            dst.truncate(frames * 2);
        }
        read_frames
    }
}

// Render only the interval between successive audible cursors. A delayed mix can
// shorten that interval even though the physical FIFO still covers the request.
fn render_lookahead(
    pcm: &mut Vec<f32>,
    frames: usize,
    advance: usize,
    next: usize,
    last: [f32; 2],
) {
    let unheard = frames + next - advance;
    pcm.copy_within(advance * 2.., 0);
    pcm.truncate(unheard * 2);
    if unheard > frames {
        compress_stereo(pcm, frames, unheard - frames);
        pcm.truncate(frames * 2);
    } else if unheard < frames {
        pcm.resize(frames * 2, 0.0);
        if unheard >= 4 {
            extend_tail(pcm, unheard);
        } else {
            // A tiny device request has too few pairs for a waveform splice.
            let pairs = pcm.as_chunks_mut::<2>().0;
            let hold = pairs[..unheard].last().copied().unwrap_or(last);
            pairs[unheard..].fill(hold);
        }
    }
}

// Prefer a whole local waveform period when the backlog allows it. Bound the search
// on the device thread and leave the clean, clock-matched path sample-for-sample intact.
fn splice_length(pcm: &[f32], budget: usize) -> usize {
    let start = pcm.len() / 8 * 2;
    let window = (pcm.len() / 8).min(128);
    let mut best = budget;
    let mut error = f32::INFINITY;
    for lag in (budget.div_ceil(2)..=budget).rev() {
        let score: f32 = (start..start + window)
            .map(|i| (pcm[i] - pcm[i + lag * 2]).powi(2))
            .sum();
        if score < error {
            best = lag;
            error = score;
        }
    }
    best
}

// Splice in the quietest matching window. Both channels share the cut and crossfade,
// so stereo phase is preserved and the rest of the block plays at its original pitch.
fn compress_stereo(pcm: &mut [f32], frames: usize, skip: usize) {
    let overlap = (frames / 8).clamp(1, 64).max(skip);
    splice_stereo(pcm, frames, skip, overlap);
}

pub(crate) fn splice_stereo(pcm: &mut [f32], frames: usize, skip: usize, overlap: usize) -> usize {
    let best = matching_window(pcm, frames, skip, overlap);
    splice_at(pcm, frames, skip, overlap, best);
    best
}

/// Retain short attacks inside a radio backlog even when the endpoints of a cut match.
pub(crate) fn splice_quiet(pcm: &mut [f32], frames: usize, skip: usize, overlap: usize) -> usize {
    let mut best = 0;
    let mut cost = f32::INFINITY;
    for start in (0..=frames - overlap).step_by(overlap) {
        let a = start * 2;
        let b = (start + skip) * 2;
        let peak = pcm[a..b + overlap * 2]
            .iter()
            .fold(0.0_f32, |v, &s| v.max(s.abs()));
        let mismatch: f32 = (0..overlap * 2)
            .map(|i| (pcm[a + i] - pcm[b + i]).powi(2))
            .sum();
        let score = peak * peak * overlap as f32 + mismatch;
        if score < cost {
            best = start;
            cost = score;
        }
    }
    splice_at(pcm, frames, skip, overlap, best);
    best
}

fn splice_at(pcm: &mut [f32], frames: usize, skip: usize, overlap: usize, best: usize) {
    for i in 0..overlap {
        let gain = (i + 1) as f32 / (overlap + 1) as f32;
        for ch in 0..2 {
            let a = (best + i) * 2 + ch;
            pcm[a] += (pcm[a + skip * 2] - pcm[a]) * gain;
        }
    }
    pcm.copy_within(
        (best + overlap + skip) * 2..(frames + skip) * 2,
        (best + overlap) * 2,
    );
}

// Lengthen the available stereo tail without slowing its pitch. Repeat
// a locally matching period, blending from the original to the delayed cursor.
pub(crate) fn extend_stereo(input: &[f32], out: &mut [f32; FRAME_FLOATS]) {
    out[..input.len()].copy_from_slice(input);
    extend_tail(out, input.len() / 2);
}

fn extend_tail(out: &mut [f32], mut frames: usize) {
    while frames < out.len() / 2 {
        let budget = (out.len() / 2 - frames).min(frames / 4);
        let skip = splice_length(&out[..frames * 2], budget);
        let start = matching_window(out, frames - skip, skip, skip);
        let cut = (start + skip) * 2;
        out.copy_within(start * 2..frames * 2, cut);
        return_advance(&mut out[cut..], skip * 2, skip);
        frames += skip;
    }
}

fn matching_window(pcm: &[f32], frames: usize, skip: usize, overlap: usize) -> usize {
    let mut best = 0;
    let mut error = f32::INFINITY;
    for start in (0..=frames - overlap).step_by(overlap) {
        let a = start * 2;
        let b = (start + skip) * 2;
        let score: f32 = (0..overlap * 2)
            .map(|i| (pcm[a + i] - pcm[b + i]).powi(2))
            .sum();
        if score < error {
            best = start;
            error = score;
        }
    }
    best
}

// The next block starts at the advanced cursor. Blend back to its nominal cursor
// before the device exhausts the FIFO, preserving a full callback for a late mixer.
fn return_advance(pcm: &mut [f32], frames: usize, skip: usize) {
    let overlap = skip;
    let best = matching_window(pcm, frames - skip, skip, overlap);
    pcm.copy_within(skip * 2..(skip + best) * 2, 0);
    for i in 0..overlap {
        let gain = (i + 1) as f32 / (overlap + 1) as f32;
        for ch in 0..2 {
            let a = (best + i) * 2 + ch;
            pcm[a] += (pcm[a + skip * 2] - pcm[a]) * (1.0 - gain);
        }
    }
}

/// Compare the DAC's elapsed time with the real pairs it has consumed, including splices.
#[derive(Default)]
struct DeviceClock {
    start: Option<Instant>,
    played: u64,
    protected_from: Option<Instant>,
    previous_request: Option<(Instant, Duration, usize)>,
    device_recovery: Option<(Instant, usize)>,
}

impl DeviceClock {
    fn spare(
        &mut self,
        fifo: &PlaybackRing,
        rate: u32,
        frames: usize,
        read: usize,
        at: Instant,
    ) -> usize {
        // An idle mixer or discarded FIFO invalidates the previous media position.
        if self
            .start
            .zip(fifo.discontinuity)
            .is_some_and(|(start, reset)| reset > start)
        {
            *self = Self::default();
        }
        if read == 0 && self.start.is_none() {
            return 0;
        }
        let start = *self.start.get_or_insert(at);
        let period = Duration::from_secs_f64(frames as f64 / f64::from(rate));
        let available = fifo.pcm.len() / 2 * rate as usize / SAMPLE_RATE as usize;
        if let Some((last, expected, depth)) =
            self.previous_request.replace((at, period, available))
        {
            if at.saturating_duration_since(last) >= expected + expected / 2 && read == frames {
                // A skipped device request left PCM in the FIFO. Return to the
                // depth seen before that stall, retaining one full mixer period.
                let period_pairs = rate as usize / 100;
                // If the radio ran dry immediately before the device stopped,
                // keep a second period to cover the next such interruption.
                let preceding_short = self
                    .protected_from
                    .is_some_and(|short| last.saturating_duration_since(short) <= expected);
                let reserve = if preceding_short && depth < period_pairs {
                    period_pairs * 2
                } else {
                    period_pairs
                };
                self.device_recovery = Some((at, depth.max(reserve)));
            }
        }
        let device_spare = match self.device_recovery {
            Some((since, floor))
                if at.saturating_duration_since(since) < Duration::from_secs(1)
                    && read == frames
                    && available > floor =>
            {
                available - floor
            }
            _ => {
                self.device_recovery = None;
                0
            }
        };
        if read < frames {
            self.protected_from = Some(at);
        }
        // Remember a shortage across once-a-minute producer pauses. A late decode
        // renews that reserve. A late device request by itself does not.
        const HOLD: Duration = Duration::from_secs(75);
        if let Some(since) = &mut self.protected_from {
            if let Some(stall) = fifo.last_stall {
                if stall > *since && stall.duration_since(*since) < HOLD {
                    *since = stall;
                }
            }
            if at.saturating_duration_since(*since) < HOLD {
                return device_spare;
            }
            self.protected_from = None;
        }
        let expected =
            (at.saturating_duration_since(start).as_secs_f64() * f64::from(rate)).round() as u64;
        // Leave a native splice of timing slack. The converter pulls a whole 10 ms
        // input block at a time, including on devices making partial requests.
        let margin_ms = if rate == SAMPLE_RATE { 3 } else { 9 };
        let debt = expected.saturating_sub(self.played + u64::from(rate) * margin_ms / 1000);
        available.min(debt as usize).max(device_spare)
    }
}

fn stereo_reader(
    ring: SharedRing,
    out_rate: u32,
) -> impl FnMut(usize, &mut Vec<f32>, Option<Instant>, bool, Instant) -> (usize, usize) {
    let mut resampler = StereoResampler::new(SAMPLE_RATE, out_rate);
    let mut in_buf: Vec<f32> = Vec::with_capacity(FRAME_FLOATS * 2);
    let mut resampled: Vec<f32> = Vec::with_capacity(FRAME_FLOATS * 4);
    let mut rs_offset = 0usize;
    let mut converted_deadlines = Deadlines::default();
    let mut history_deadline = None;

    let mut clock = DeviceClock::default();
    let mut read_budget =
        move |fifo: &mut PlaybackRing, frames: usize, read, end: Option<Instant>, extra: bool| {
            if !extra {
                fifo.request_pairs = (frames * SAMPLE_RATE as usize).div_ceil(out_rate as usize);
            }
            let mut spare = fifo.spare(out_rate);
            if let Some(tail) = end.filter(|_| !extra) {
                let at = tail - Duration::from_secs_f64(frames as f64 / f64::from(out_rate));
                spare = spare.max(clock.spare(fifo, out_rate, frames, read, at));
            }
            clock.played += read as u64;
            spare
        };
    move |needed_frames: usize, dst: &mut Vec<f32>, end, extra, now| {
        dst.clear();
        let needed_floats = needed_frames * 2;
        if out_rate == SAMPLE_RATE {
            let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
            r.expire(now);
            r.device_tail = end;
            let avail = r.pcm.len().min(needed_floats);
            r.deadlines.take(avail, None);
            for _ in 0..avail {
                dst.push(r.pcm.pop_front().unwrap_or(0.0));
            }
            dst.resize(needed_floats, 0.0);
            return (
                avail / 2,
                read_budget(&mut r, needed_frames, avail / 2, end, extra),
            );
        }

        let expired = converted_deadlines.expired_prefix(now);
        converted_deadlines.take(expired, None);
        rs_offset += expired;
        if history_deadline.is_some_and(|deadline| deadline <= now) {
            resampler = StereoResampler::new(SAMPLE_RATE, out_rate);
            history_deadline = None;
        }
        // Resample 48 kHz stereo from `ring` into `out_rate` stereo.
        while resampled.len().saturating_sub(rs_offset) < needed_floats {
            if rs_offset > 0 {
                resampled.drain(..rs_offset);
                rs_offset = 0;
            }
            in_buf.clear();
            let deadline = {
                let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
                r.expire(now);
                let take = r.deadlines.first_len().min(FRAME_FLOATS);
                let deadline = r.deadlines.take(take, None);
                for _ in 0..take {
                    in_buf.push(r.pcm.pop_front().unwrap_or(0.0));
                }
                deadline
            };
            let Some(deadline) = deadline else { break };
            let start = resampled.len();
            resampler.process_interleaved(&in_buf, 2, &mut resampled);
            // Only the first four input periods can interpolate samples from
            // the preceding span. Date the rest of the converted run separately.
            let produced = resampled.len() - start;
            let overlap = produced.min(2 * (4 * out_rate as usize).div_ceil(SAMPLE_RATE as usize));
            let shared = history_deadline.unwrap_or(deadline).min(deadline);
            converted_deadlines.push(overlap, shared);
            converted_deadlines.push(produced - overlap, deadline);
            history_deadline = Some(if in_buf.len() >= 8 { deadline } else { shared });
        }

        let avail = resampled.len().saturating_sub(rs_offset).min(needed_floats);
        converted_deadlines.take(avail, None);
        dst.extend_from_slice(&resampled[rs_offset..rs_offset + avail]);
        rs_offset += avail;
        if rs_offset >= resampled.len() {
            resampled.clear();
            rs_offset = 0;
        }
        dst.resize(needed_floats, 0.0);
        let mut r = ring.lock().unwrap_or_else(|e| e.into_inner());
        let converted = resampled.len().saturating_sub(rs_offset) / 2;
        r.converted_pairs = converted * SAMPLE_RATE as usize / out_rate as usize;
        r.device_tail = end.and_then(|at| {
            at.checked_add(Duration::from_secs_f64(
                converted as f64 / f64::from(out_rate),
            ))
        });
        (
            avail / 2,
            read_budget(&mut r, needed_frames, avail / 2, end, extra),
        )
    }
}
