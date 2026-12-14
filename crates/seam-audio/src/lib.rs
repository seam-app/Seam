//! Real-time system audio capture, Opus encoding/decoding, adaptive jitter buffering with
//! in-band FEC + PLC, multi-source mixing, and playback for Seam.
//!
//! All internal PCM buffers use 48 kHz interleaved stereo `f32` (`[-1.0, 1.0]`) in 10 ms frames
//! (`480` stereo samples = `960` `f32`s per frame).

pub mod capture;
pub mod codec;
mod deadlines;
pub mod jitter;
pub mod mixer;
pub mod mock;
pub mod packet;
pub mod playback;
pub mod resample;
pub mod scheduling;
pub mod silence;

#[cfg(target_os = "windows")]
pub mod capture_windows;

#[cfg(target_os = "macos")]
pub mod capture_macos;

#[cfg(target_os = "linux")]
pub mod capture_linux;
#[cfg(target_os = "linux")]
mod pulse;

use std::sync::Arc;

use thiserror::Error;

/// Standard Seam audio sample rate (48 kHz, native Opus fullband rate).
pub const SAMPLE_RATE: u32 = 48_000;

/// Stereo channel count.
pub const CHANNELS: usize = 2;

/// Frame duration in milliseconds (10 ms low-latency Opus frames).
pub const FRAME_MS: usize = 10;

/// Samples per channel in one 10 ms frame at 48 kHz (`480`).
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * FRAME_MS) / 1000;

/// Interleaved `f32` values in one 10 ms stereo frame (`960`).
pub const FRAME_FLOATS: usize = FRAME_SAMPLES * CHANNELS;

/// Sink-side software buffering target, in 48 kHz stereo pairs.
const BUFFER_TARGET: usize = 4 * FRAME_SAMPLES;

/// Maximum reversible splice on a regular source with one prefetched block.
const PLAYBACK_ADVANCE: usize = FRAME_SAMPLES * 3 / 10;

/// Default Opus target bitrate (112 kbit/s stereo — within the 96–128 kbit/s sweet spot).
pub const DEFAULT_BITRATE_BPS: u32 = 112_000;

/// Maximum encoded Opus payload bytes accepted per 10 ms frame.
pub const MAX_OPUS_PACKET_BYTES: usize = 1180;

/// Errors produced by audio capture, playback, or codec layers.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("system audio recording permission is required")]
    PermissionNeeded,
    #[error("no default audio device available")]
    NoDevice,
    #[error("audio device changed or invalidated")]
    DeviceChanged,
    #[error("opus codec error: {0}")]
    Codec(String),
    #[error("audio backend error: {0}")]
    Backend(String),
}

/// Callback receiving 48 kHz stereo interleaved `f32` PCM chunks from system audio capture.
pub type CaptureCallback = Box<dyn FnMut(&[f32]) + Send + 'static>;

/// Running system-audio capture session. Dropping the handle stops capture cleanly.
pub trait CaptureStream: Send {
    fn stop(&mut self);
    fn local_mute_unsupported(&self) -> bool {
        false
    }
}

/// Running audio playback session fed 48 kHz stereo interleaved `f32` frames.
pub trait PlaybackStream: Send {
    /// Push one 10 ms 48 kHz stereo frame (`960` interleaved `f32`s) to the output device.
    fn write_frame(&mut self, pcm: &[f32; FRAME_FLOATS]) -> Result<(), AudioError>;
    /// A settled source can expose a small part of an already decoded reserve block.
    fn write_ahead(&mut self, pcm: &[f32; FRAME_FLOATS], _regular: bool) -> Result<(), AudioError> {
        self.write_frame(pcm)
    }
    /// Unplayed software PCM in 48 kHz stereo pairs, including converter output.
    fn buffered_pairs(&self) -> usize {
        0
    }
    /// Buffered PCM and the last hardware request, in 48 kHz stereo pairs.
    fn buffer_status(&self) -> (usize, usize) {
        (self.buffered_pairs(), FRAME_SAMPLES)
    }
    /// Queue a mixed block with its production start time and shared FIFO recovery state.
    fn write_mixed(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        regular: bool,
        _recover: bool,
        _started: std::time::Instant,
    ) -> Result<(), AudioError> {
        self.write_ahead(pcm, regular)
    }
    /// Queue mixed PCM with the source lookahead available at native playback.
    fn write_with_lookahead(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        lookahead_pairs: usize,
        recover: bool,
        started: std::time::Instant,
    ) -> Result<(), AudioError> {
        self.write_mixed(pcm, lookahead_pairs > 0, recover, started)
    }
    /// Latest time at which software may hand this block to the output device.
    fn write_before(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        lookahead: usize,
        recover: bool,
        started: std::time::Instant,
        deadline: std::time::Instant,
    ) -> Result<(), AudioError> {
        if std::time::Instant::now() < deadline {
            self.write_with_lookahead(pcm, lookahead, recover, started)?;
        }
        Ok(())
    }
    /// Estimated time from the last write until its first sample reaches the DAC.
    /// The in-memory backend delivers a write immediately.
    fn latency_ms(&self) -> f64 {
        0.0
    }
    /// Software FIFO portion of the latency estimate for the last write.
    fn fifo_latency_ms(&self) -> f64 {
        0.0
    }
    /// Cumulative stereo pairs removed by the device handoff deadline.
    fn expired_pairs(&self) -> u64 {
        0
    }
    fn stop(&mut self);
}

/// Abstract audio I/O backend implemented natively (Windows WASAPI / macOS Core Audio + cpal)
/// and in-memory ([`mock::MockAudioBackend`]) for deterministic headless testing.
pub trait AudioBackend: Send + Sync {
    /// Recover endpoint mute ownership left behind by an interrupted session.
    fn initialize(&self, _config_dir: &std::path::Path) {}

    /// Start capturing system audio output (loopback) as 48 kHz stereo `f32`, invoking `on_pcm`
    /// on a dedicated capture thread.
    ///
    /// `mute_local`: best-effort silence of local speakers while tapping (on macOS 15+ uses
    /// `CATapMuted`; Windows checks that loopback survives endpoint mute).
    fn start_capture(
        &self,
        mute_local: bool,
        on_pcm: CaptureCallback,
    ) -> Result<Box<dyn CaptureStream>, AudioError>;

    /// Native backends provide the device time of the first sample. Older backends
    /// estimate it from callback delivery and buffer length.
    fn start_timed_capture(
        &self,
        mute_local: bool,
        mut callback: capture::TimedCaptureCallback,
    ) -> Result<Box<dyn CaptureStream>, AudioError> {
        self.start_capture(
            mute_local,
            Box::new(move |pcm| {
                let now = std::time::Instant::now();
                callback(
                    pcm,
                    now.checked_sub(capture::sample_duration(pcm.len()))
                        .unwrap_or(now),
                );
            }),
        )
    }

    /// Start playback to the current default output device, automatically following default
    /// output device changes.
    fn start_playback(&self) -> Result<Box<dyn PlaybackStream>, AudioError>;

    /// Request OS permission for system audio capture (macOS System Audio Recording prompt /
    /// System Settings pane; no-op on Windows).
    fn request_permission(&self);
}

/// Native OS audio backend (WASAPI loopback on Windows, Core Audio process tap on macOS 15+,
/// `cpal` default-device playback on both).
#[derive(Default)]
pub struct NativeAudioBackend {
    #[cfg(windows)]
    config_dir: std::sync::OnceLock<std::path::PathBuf>,
}

impl AudioBackend for NativeAudioBackend {
    #[cfg(windows)]
    fn initialize(&self, config_dir: &std::path::Path) {
        self.config_dir.get_or_init(|| {
            capture_windows::recover_local_mute(config_dir);
            config_dir.to_owned()
        });
    }

    fn start_capture(
        &self,
        mute_local: bool,
        on_pcm: CaptureCallback,
    ) -> Result<Box<dyn CaptureStream>, AudioError> {
        self.start_timed_capture(mute_local, capture::with_pcm_only(on_pcm))
    }

    fn start_timed_capture(
        &self,
        mute_local: bool,
        on_pcm: capture::TimedCaptureCallback,
    ) -> Result<Box<dyn CaptureStream>, AudioError> {
        #[cfg(target_os = "windows")]
        {
            capture_windows::start_wasapi_loopback_timed(
                mute_local,
                self.config_dir.get().cloned(),
                on_pcm,
            )
        }
        #[cfg(target_os = "macos")]
        {
            capture_macos::start_process_tap_timed(mute_local, on_pcm)
        }
        #[cfg(target_os = "linux")]
        {
            // Not muted on Linux yet; the stream says so (`local_mute_unsupported`).
            let _ = mute_local;
            capture_linux::start_monitor_capture(on_pcm)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            let _ = (mute_local, on_pcm);
            Err(AudioError::Backend(
                "system audio capture is only supported on Windows, macOS and Linux".into(),
            ))
        }
    }

    fn start_playback(&self) -> Result<Box<dyn PlaybackStream>, AudioError> {
        playback::CpalPlayback::start()
    }

    fn request_permission(&self) {
        #[cfg(target_os = "macos")]
        {
            capture_macos::request_audio_capture_permission();
        }
    }
}

/// Construct the native OS [`AudioBackend`].
pub fn native_backend() -> Arc<dyn AudioBackend> {
    Arc::new(NativeAudioBackend::default())
}
