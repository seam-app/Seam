//! Playout on Linux: a playback stream of the PulseAudio protocol, which PulseAudio and
//! PipeWire's `pipewire-pulse` both serve. It is fed from the same FIFO, by the same reader, as
//! the `cpal` stream of the other systems; only the last step differs.
//!
//! Why not `cpal` here: its only stable Linux host is ALSA, and on a desktop ALSA's default
//! device is the sound server's plug-in, one more buffer whose size and timing Seam does not
//! control. The server's own protocol says how much it holds and asks for what it needs.
//!
//! No output is named, so the server plays the stream on the default output and moves it when
//! the user changes the default.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pulseaudio::protocol::{self, stream::BufferAttr, stream::StreamFlags};
use pulseaudio::{AsPlaybackSource, Client};

use super::{timed_output_reader, CpalPlayback, PlaybackRing, SharedRing, DEVICE_POLL_INTERVAL};
use crate::pulse::{wait_for, Connector, ANSWER_LIMIT};
use crate::{AudioError, PlaybackStream, CHANNELS, FRAME_FLOATS, SAMPLE_RATE};

const BYTES_PER_PAIR: usize = 4 * CHANNELS;
/// What the server is asked to hold in all, its own output included: two 10 ms frames.
const TARGET_BYTES: u32 = (2 * FRAME_FLOATS * 4) as u32;
/// The smallest refill the server asks for: half a frame.
const MIN_REQUEST_BYTES: u32 = (FRAME_FLOATS * 4 / 2) as u32;

fn backend(context: &str, error: impl std::fmt::Display) -> AudioError {
    AudioError::Backend(format!("{context}: {error}"))
}

fn pairs_duration(pairs: usize) -> Duration {
    Duration::from_secs_f64(pairs as f64 / f64::from(SAMPLE_RATE))
}

/// How much at the start of a request belongs to a time that has passed. The server keeps counting
/// while it is not answered (a busy or sleeping computer), and then asks for the whole gap at
/// once; only the last `target` bytes are still to be heard, so only they may take real sound.
fn missed_bytes(requested: usize, target: usize) -> usize {
    requested.saturating_sub(target) / BYTES_PER_PAIR * BYTES_PER_PAIR
}

/// A connection to the sound server with one playback stream on it.
struct Output {
    client: Client,
    /// Held for its `Drop`, which tells the server to end the stream without waiting for it.
    _stream: pulseaudio::PlaybackStream,
}

impl Output {
    fn open(ring: SharedRing, connector: &mut Connector, stop: &AtomicBool) -> Result<Self, AudioError> {
        let client = connector.connect()?;
        let mut props = protocol::Props::new();
        props.set(protocol::Prop::MediaName, c"Seam shared audio");
        let params = protocol::PlaybackStreamParams {
            sample_spec: protocol::SampleSpec {
                format: protocol::SampleFormat::Float32Le,
                channels: CHANNELS as u8,
                sample_rate: SAMPLE_RATE,
            },
            channel_map: protocol::ChannelMap::stereo(),
            buffer_attr: BufferAttr {
                max_length: u32::MAX,
                target_length: TARGET_BYTES,
                // Start at once and keep going through a gap: the reader pads with silence.
                pre_buffering: 0,
                minimum_request_length: MIN_REQUEST_BYTES,
                fragment_size: u32::MAX,
            },
            flags: StreamFlags { adjust_latency: true, ..Default::default() },
            props,
            ..Default::default()
        };

        // What the server really keeps queued; it may refuse a target as short as the one asked.
        let target = Arc::new(AtomicU32::new(TARGET_BYTES));
        let server_target = Arc::clone(&target);
        let mut pull_stereo = timed_output_reader(ring, SAMPLE_RATE);
        let mut scratch: Vec<f32> = Vec::with_capacity(FRAME_FLOATS * 2);
        let source = move |buffer: &mut [u8]| {
            let now = Instant::now();
            let target = server_target.load(Ordering::Relaxed) as usize;
            let requested = buffer.len();
            let (missed, buffer) = buffer.split_at_mut(missed_bytes(requested, target));
            missed.fill(0);
            let pairs = buffer.len() / BYTES_PER_PAIR;
            // The server asks for what its queue lacks of the target, so the last sample of this
            // request is heard one whole target from now.
            let end = now.checked_add(pairs_duration(target / BYTES_PER_PAIR));
            pull_stereo(pairs, &mut scratch, end, now);
            buffer.fill(0);
            for (bytes, sample) in buffer.as_chunks_mut::<4>().0.iter_mut().zip(&scratch) {
                *bytes = sample.to_le_bytes();
            }
            // Always the whole request: an answer of nothing would end the stream.
            requested
        };
        let stream = wait_for(client.create_playback_stream(params, source.as_playback_source()), ANSWER_LIMIT, stop)
            .ok_or_else(|| AudioError::Backend("the sound server does not answer".into()))?
            .map_err(|e| backend("open a playback stream on the default output", e))?;
        target.store(stream.buffer_attr().target_length, Ordering::Relaxed);
        tracing::debug!(target_bytes = stream.buffer_attr().target_length, "sound server output buffer");
        Ok(Self { client, _stream: stream })
    }

    /// False once the sound server is gone (it was restarted, or the session ended) or does
    /// not answer.
    fn alive(&self, stop: &AtomicBool) -> bool {
        wait_for(self.client.server_info(), ANSWER_LIMIT, stop).is_some_and(|answer| answer.is_ok())
    }
}

pub(super) fn start() -> Result<Box<dyn PlaybackStream>, AudioError> {
    let ring: SharedRing = Arc::new(Mutex::new(PlaybackRing::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let mut connector = Connector::default();
    let first = Output::open(Arc::clone(&ring), &mut connector, &stop)?;

    let ring_w = Arc::clone(&ring);
    let stop_w = Arc::clone(&stop);
    // The supervisor only watches for a sound server that went away and connects again; the
    // server itself moves the stream when the default output changes.
    let worker = std::thread::Builder::new()
        .name("seam-audio-play".into())
        .spawn(move || {
            let mut output = Some(first);
            while !stop_w.load(Ordering::Acquire) {
                std::thread::park_timeout(DEVICE_POLL_INTERVAL);
                if stop_w.load(Ordering::Acquire) {
                    break;
                }
                if output.as_ref().is_some_and(|output| output.alive(&stop_w)) {
                    continue;
                }
                if output.take().is_some() {
                    tracing::info!("the sound server went away; opening the playback stream again");
                }
                *ring_w.lock().unwrap_or_else(|e| e.into_inner()) = PlaybackRing::new();
                output = Output::open(Arc::clone(&ring_w), &mut connector, &stop_w).ok();
            }
            // Dropping the output tells the server to end the stream, without waiting for it.
        })
        .map_err(|e| backend("failed to spawn playback thread", e))?;

    Ok(Box::new(CpalPlayback { ring, latency_ms: 0.0, fifo_latency_ms: 0.0, stop, worker: Some(worker) }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_for_a_past_gap_gives_the_sound_to_its_end() {
        let target = TARGET_BYTES as usize;
        assert_eq!(missed_bytes(target / 2, target), 0);
        assert_eq!(missed_bytes(target, target), 0);
        assert_eq!(missed_bytes(target + 4800, target), 4800);
        assert_eq!(missed_bytes(target + 4803, target), 4800, "whole stereo pairs only");
    }
}
