//! System audio capture on Linux: the *monitor* of the default output.
//!
//! PulseAudio gives every output a monitor source that carries exactly what that output plays,
//! and PipeWire's `pipewire-pulse` serves the same protocol with the same names. So one client of
//! the PulseAudio protocol covers both sound servers, without linking either library.
//!
//! What this does not do yet: silence this computer's own speakers while its sound plays on
//! another one. The two servers disagree on whether a muted output still feeds its monitor, so
//! muting would lose the stream on one of them. The stream reports that through
//! [`CaptureStream::local_mute_unsupported`].

use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use pulseaudio::protocol::{self, stream::BufferAttr, stream::StreamFlags};
use pulseaudio::{Client, RecordStream};

use crate::capture::{sample_duration, TimedCaptureCallback};
use crate::pulse::{wait_for, Connector, ANSWER_LIMIT};
use crate::{AudioError, CaptureStream, CHANNELS, FRAME_FLOATS, SAMPLE_RATE};

/// How often to check that the default output is still the one being captured.
const FOLLOW_INTERVAL: Duration = Duration::from_secs(2);

fn backend(context: &str, error: impl std::fmt::Display) -> AudioError {
    AudioError::Backend(format!("{context}: {error}"))
}

/// Bytes of little-endian `f32` from the server to samples, carrying a sample that was split
/// between two messages.
#[derive(Default)]
pub(crate) struct SampleAssembler {
    partial: Vec<u8>,
    pcm: Vec<f32>,
}

impl SampleAssembler {
    /// Whole stereo pairs available after adding `bytes`. The slice is valid until the next call.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> &[f32] {
        self.pcm.clear();
        self.partial.extend_from_slice(bytes);
        let pair = 4 * CHANNELS;
        let whole = self.partial.len() / pair * pair;
        self.pcm.extend(
            self.partial[..whole]
                .as_chunks::<4>()
                .0
                .iter()
                .map(|&sample| f32::from_le_bytes(sample))
                .map(|sample| if sample.is_finite() { sample } else { 0.0 }),
        );
        self.partial.drain(..whole);
        &self.pcm
    }
}

type SharedCallback = Arc<Mutex<TimedCaptureCallback>>;

fn no_answer() -> AudioError {
    AudioError::Backend("the sound server does not answer".into())
}

fn default_sink(client: &Client, stop: &AtomicBool) -> Result<CString, AudioError> {
    wait_for(client.server_info(), ANSWER_LIMIT, stop)
        .ok_or_else(no_answer)?
        .map_err(|e| backend("ask the sound server for its default output", e))?
        .default_sink_name
        .ok_or_else(|| AudioError::Backend("the sound server has no default output".into()))
}

/// A capture stream and the switch that ends its deliveries.
///
/// Dropping a stream only tells the server to end it; what the server had already sent still
/// arrives. So each stream delivers through a switch that is read under the callback's lock:
/// dropping the tap turns it off and takes that lock once, after which this stream has made its
/// last call. A stopped capture, and a stream that was replaced, deliver nothing more.
struct Tap {
    live: Arc<AtomicBool>,
    callback: SharedCallback,
    /// Held for its `Drop`, which tells the server to end the stream without waiting for it.
    _stream: RecordStream,
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
        // A delivery that is under way ends before this returns.
        drop(self.callback.lock());
    }
}

fn open_stream(client: &Client, sink: &CString, callback: SharedCallback, stop: &AtomicBool) -> Result<Tap, AudioError> {
    let monitor = CString::new([sink.as_bytes(), b".monitor"].concat())
        .map_err(|e| backend("name the monitor source", e))?;
    let mut props = protocol::Props::new();
    props.set(protocol::Prop::MediaName, c"Seam system audio");
    let params = protocol::RecordStreamParams {
        sample_spec: protocol::SampleSpec {
            format: protocol::SampleFormat::Float32Le,
            channels: CHANNELS as u8,
            sample_rate: SAMPLE_RATE,
        },
        channel_map: protocol::ChannelMap::stereo(),
        source_name: Some(monitor),
        // One 10 ms frame per message, and ask the server to keep the source's own latency to it.
        buffer_attr: BufferAttr {
            max_length: u32::MAX,
            fragment_size: (FRAME_FLOATS * 4) as u32,
            ..Default::default()
        },
        flags: StreamFlags { adjust_latency: true, ..Default::default() },
        props,
        ..Default::default()
    };
    let mut assembler = SampleAssembler::default();
    let live = Arc::new(AtomicBool::new(true));
    let (delivering, deliver_to) = (live.clone(), callback.clone());
    let sink = move |bytes: &[u8]| {
        let pcm = assembler.push(bytes);
        if pcm.is_empty() {
            return;
        }
        let now = Instant::now();
        let first = now.checked_sub(sample_duration(pcm.len())).unwrap_or(now);
        if let Ok(mut callback) = deliver_to.lock() {
            // Read under the lock, see `Tap`.
            if delivering.load(Ordering::Acquire) {
                callback(pcm, first);
            }
        }
    };
    let stream = wait_for(client.create_record_stream(params, sink), ANSWER_LIMIT, stop)
        .ok_or_else(no_answer)?
        .map_err(|e| backend("open the monitor of the default output", e))?;
    Ok(Tap { live, callback, _stream: stream })
}

/// One connection to the sound server with the capture stream on it. A stream lives and dies
/// with its connection: after the server was restarted nothing arrives on either any more, so
/// both are replaced together.
struct Connection {
    client: Client,
    sink: CString,
    /// Held for its `Drop`, which ends the stream and its deliveries.
    _tap: Tap,
}

impl Connection {
    fn open(connector: &mut Connector, callback: &SharedCallback, stop: &AtomicBool) -> Result<Self, AudioError> {
        let client = connector.connect()?;
        let sink = default_sink(&client, stop)?;
        let tap = open_stream(&client, &sink, callback.clone(), stop)?;
        Ok(Self { client, sink, _tap: tap })
    }

    /// The same connection if the default output is still the captured one, a stream on the
    /// new default output if it changed, and nothing if the server did not answer.
    fn follow(self, callback: &SharedCallback, stop: &AtomicBool) -> Option<Self> {
        let current = match default_sink(&self.client, stop) {
            Ok(current) => current,
            Err(error) => {
                tracing::info!(%error, "the sound server went away; capture will connect again");
                return None;
            }
        };
        if current == self.sink {
            return Some(self);
        }
        let Self { client, _tap: old, .. } = self;
        // The old output's last delivery is made before the new one's first.
        drop(old);
        match open_stream(&client, &current, callback.clone(), stop) {
            Ok(tap) => Some(Self { client, sink: current, _tap: tap }),
            Err(error) => {
                tracing::info!(%error, "the new default output could not be captured; connecting again");
                None
            }
        }
    }
}

struct MonitorCapture {
    stop: Arc<AtomicBool>,
    follower: Option<JoinHandle<()>>,
}

impl CaptureStream for MonitorCapture {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(follower) = self.follower.take() {
            follower.thread().unpark();
            let _ = follower.join();
        }
    }

    fn local_mute_unsupported(&self) -> bool {
        true
    }
}

impl Drop for MonitorCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Start capturing what the default output plays, as 48 kHz stereo `f32`. Follows the default
/// output when the user changes it, and connects again when the sound server was restarted.
pub(crate) fn start_monitor_capture(on_pcm: TimedCaptureCallback) -> Result<Box<dyn CaptureStream>, AudioError> {
    let callback: SharedCallback = Arc::new(Mutex::new(on_pcm));
    let stop = Arc::new(AtomicBool::new(false));
    let mut connector = Connector::default();
    let first = Connection::open(&mut connector, &callback, &stop)?;

    let stopped = stop.clone();
    let follower = std::thread::Builder::new()
        .name("seam-audio-capture".into())
        .spawn(move || {
            let mut connection = Some(first);
            while !stopped.load(Ordering::Acquire) {
                std::thread::park_timeout(FOLLOW_INTERVAL);
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                connection = match connection.take() {
                    Some(connection) => connection.follow(&callback, &stopped),
                    // No sound server at the last look: try again, at every tick until there is one.
                    None => match Connection::open(&mut connector, &callback, &stopped) {
                        Ok(connection) => {
                            tracing::info!("capture is connected to the sound server again");
                            Some(connection)
                        }
                        Err(_) => None,
                    },
                };
            }
        })
        .map_err(|e| backend("start the capture thread", e))?;
    Ok(Box::new(MonitorCapture { stop, follower: Some(follower) }))
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;

    use futures::executor::block_on;
    use pulseaudio::AsPlaybackSource;

    use super::*;

    #[test]
    fn samples_split_between_two_messages_are_put_back_together() {
        let mut assembler = SampleAssembler::default();
        let samples = [0.25f32, -0.5, 1.0, f32::NAN, 0.125, -1.0];
        let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
        // Seven bytes: not even one stereo pair yet.
        assert_eq!(assembler.push(&bytes[..7]), &[] as &[f32]);
        // Up to byte 18: two whole pairs, and two bytes of the third kept for later.
        assert_eq!(assembler.push(&bytes[7..18]), &[0.25, -0.5, 1.0, 0.0], "a NaN from the server is silence");
        assert_eq!(assembler.push(&bytes[18..]), &[0.125, -1.0]);
        assert_eq!(assembler.push(&[]), &[] as &[f32]);
    }

    const TONE_HZ: f32 = 440.0;

    fn tone(pair_index: usize) -> f32 {
        0.5 * (TAU * TONE_HZ * pair_index as f32 / SAMPLE_RATE as f32).sin()
    }

    /// Level and pitch (from zero crossings) of the left channel, for each 100 ms.
    fn windows(pcm: &[f32]) -> Vec<(f32, f32)> {
        let left: Vec<f32> = pcm.iter().step_by(CHANNELS).copied().collect();
        left.as_chunks::<{ SAMPLE_RATE as usize / 10 }>()
            .0
            .iter()
            .map(|chunk| {
                let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32).sqrt();
                let rising = chunk.windows(2).filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0).count();
                (rms, rising as f32 * 10.0)
            })
            .collect()
    }

    /// The loudest 100 ms: its level and its pitch.
    fn loudest_window(pcm: &[f32]) -> (f32, f32) {
        windows(pcm).into_iter().fold((0.0, 0.0), |best, current| if current.0 > best.0 { current } else { best })
    }

    fn required(variable: &str) -> bool {
        if std::env::var(variable).is_ok_and(|v| v == "1") {
            return true;
        }
        assert!(
            std::env::var("SEAM_REQUIRE_LINUX_TESTS").is_err(),
            "{variable} is not set but the Linux tests are required"
        );
        eprintln!("skipped: {variable} is not 1");
        false
    }

    fn heard_tone(heard: &Arc<Mutex<Vec<f32>>>) -> bool {
        heard_tone_within(heard, Duration::from_secs(10))
    }

    fn heard_tone_within(heard: &Arc<Mutex<Vec<f32>>>, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            let (level, pitch) = loudest_window(&heard.lock().unwrap());
            // A sine of amplitude 0.5 has an RMS of 0.35.
            if (0.3..0.4).contains(&level) && (pitch - TONE_HZ).abs() < 15.0 {
                return true;
            }
            if Instant::now() >= deadline {
                eprintln!("loudest 100 ms: level {level}, pitch {pitch} Hz");
                eprintln!("every 100 ms (level, pitch): {:?}", windows(&heard.lock().unwrap()));
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Starts a capture and waits until sound arrives at its real rate. A null sink nobody listens
    /// to works two seconds ahead, and delivers nothing more until that time has passed.
    fn listen() -> (Box<dyn CaptureStream>, Arc<Mutex<Vec<f32>>>) {
        let heard: Arc<Mutex<Vec<f32>>> = Arc::default();
        let sink = heard.clone();
        let capture = start_monitor_capture(Box::new(move |pcm, _| sink.lock().unwrap().extend_from_slice(pcm)))
            .expect("capture starts against the test sound server");
        assert!(reaches_its_real_rate(&heard, Duration::from_secs(10)), "the capture never reached its real rate");
        (capture, heard)
    }

    /// Sound arrives at the rate it is played at, for half a second on end.
    fn reaches_its_real_rate(heard: &Arc<Mutex<Vec<f32>>>, limit: Duration) -> bool {
        let step = Duration::from_millis(250);
        let expected = SAMPLE_RATE as usize * CHANNELS / 4;
        let deadline = Instant::now() + limit;
        let mut steady = 0;
        while steady < 2 {
            if Instant::now() >= deadline {
                return false;
            }
            let before = heard.lock().unwrap().len();
            std::thread::sleep(step);
            let arrived = heard.lock().unwrap().len().saturating_sub(before);
            steady = if (expected * 8 / 10..expected * 12 / 10).contains(&arrived) { steady + 1 } else { 0 };
        }
        true
    }

    /// Plays the tone through Seam's playout: one frame every 10 ms, as the receiver's clock does it.
    fn play_frames(playback: &mut dyn crate::PlaybackStream, frames: u32) {
        let mut pair = 0usize;
        let started = Instant::now();
        for frame_index in 0..frames {
            let mut frame = [0.0f32; FRAME_FLOATS];
            for stereo in frame.as_chunks_mut::<CHANNELS>().0 {
                stereo.fill(tone(pair));
                pair += 1;
            }
            playback.write_frame(&frame).expect("a frame is accepted");
            let due = started + Duration::from_millis(10) * (frame_index + 1);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
    }

    fn run(program: &str, arguments: &[&str]) {
        let status = std::process::Command::new(program).args(arguments).status();
        assert!(status.is_ok_and(|s| s.success()), "{program} {arguments:?} failed");
    }

    /// LNX-12. The sound server is restarted while Seam shares sound (an update of PipeWire, a
    /// crash of the server, `systemctl --user restart`). Every connection to it ends. Capture and
    /// playout both have to notice and connect to the new server by themselves; before the
    /// fix capture kept asking on the dead connection and stayed silent until Seam restarted.
    #[test]
    fn capture_and_playout_come_back_after_the_sound_server_was_restarted() {
        if !required("SEAM_PULSE_TEST") {
            return;
        }
        let (mut capture, heard) = listen();
        let mut playback = crate::playback::CpalPlayback::start().expect("playout starts on the test machine");

        run("pulseaudio", &["--kill"]);
        // Gone for longer than one look of the capture thread, so that it also meets "no server".
        std::thread::sleep(FOLLOW_INTERVAL + Duration::from_secs(1));
        run("pulseaudio", &["--daemonize=yes", "--exit-idle-time=-1"]);
        run("pactl", &["load-module", "module-null-sink", "sink_name=seam_test"]);
        run("pactl", &["set-default-sink", "seam_test"]);
        let restarted = Instant::now();

        assert!(
            reaches_its_real_rate(&heard, Duration::from_secs(30)),
            "capture did not come back after the sound server was restarted"
        );
        println!("capture was back {:?} after the new sound server was up", restarted.elapsed());
        heard.lock().unwrap().clear();
        assert!(loudest_window(&heard.lock().unwrap()).0 < 0.001);

        // Playout looks for a lost server once a second. Frames written before it has connected
        // again are dropped, so the tone is played until it is heard.
        let mut came_back = false;
        for _ in 0..10 {
            play_frames(playback.as_mut(), 200);
            if heard_tone_within(&heard, Duration::from_secs(1)) {
                came_back = true;
                break;
            }
        }
        assert!(came_back, "after the restart Seam's playout was not captured");
        playback.stop();
        capture.stop();
    }

    /// Processor time each thread of this process has used, by thread name, in nanoseconds.
    fn processor_time() -> std::collections::BTreeMap<String, u64> {
        let mut used = std::collections::BTreeMap::new();
        for task in std::fs::read_dir("/proc/self/task").into_iter().flatten().flatten() {
            let read = |file: &str| std::fs::read_to_string(task.path().join(file)).unwrap_or_default();
            let name = read("comm").trim().to_owned();
            let on_cpu: u64 = read("schedstat").split_whitespace().next().and_then(|v| v.parse().ok()).unwrap_or(0);
            *used.entry(name).or_insert(0) += on_cpu;
        }
        used
    }

    /// LNX-23, a measurement and not a pass-or-fail test. The client library clears a megabyte
    /// of memory twice for every time its socket wakes it. This prints what capture and playout
    /// cost in processor time with a real sound server, and what clearing that memory costs on
    /// this machine, so that the size of the problem is known and not guessed.
    ///
    ///   SEAM_PULSE_TEST=1 cargo test --release -p seam-audio --lib measure_the_processor_time -- --ignored --nocapture
    #[test]
    #[ignore = "a measurement: run in release mode against a real sound server"]
    fn measure_the_processor_time_of_capture_and_playout() {
        if !required("SEAM_PULSE_TEST") {
            return;
        }
        const SECONDS: u32 = 10;
        let total = |used: &std::collections::BTreeMap<String, u64>| used.values().sum::<u64>();
        let phase = |label: &str, work: &mut dyn FnMut()| {
            let before = processor_time();
            let started = Instant::now();
            work();
            let seconds = started.elapsed().as_secs_f64();
            let after = processor_time();
            let spent = total(&after).saturating_sub(total(&before)) as f64 / 1e6;
            println!("{label}: {:.2} ms of processor time per second ({:.2} % of one core)", spent / seconds, spent / seconds / 10.0);
            for (name, time) in &after {
                let delta = time.saturating_sub(*before.get(name).unwrap_or(&0)) as f64 / 1e6;
                if delta / seconds >= 0.05 {
                    println!("    thread {name}: {:.2} ms per second", delta / seconds);
                }
            }
        };

        phase("nothing running", &mut || std::thread::sleep(Duration::from_secs(SECONDS.into())));

        let messages = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = messages.clone();
        let mut capture = start_monitor_capture(Box::new(move |_, _| {
            counted.fetch_add(1, Ordering::Relaxed);
        }))
        .expect("capture starts against the test sound server");
        // A null sink nobody listens to hands over two seconds at once before it keeps time.
        std::thread::sleep(Duration::from_secs(4));
        messages.store(0, Ordering::Relaxed);
        phase("capture", &mut || std::thread::sleep(Duration::from_secs(SECONDS.into())));
        let per_second = messages.load(Ordering::Relaxed) as f64 / f64::from(SECONDS);
        println!("capture delivered {per_second:.0} messages per second");

        let mut playback = crate::playback::CpalPlayback::start().expect("playout starts on the test machine");
        play_frames(playback.as_mut(), 100);
        phase("capture and playout", &mut || play_frames(playback.as_mut(), SECONDS * 100));
        playback.stop();
        capture.stop();

        // What the library does on every wake-up of its socket: grow its buffer by a megabyte
        // of zeros, twice, and cut it back.
        let mut buffer: Vec<u8> = Vec::new();
        let rounds = 2000u32;
        let started = Instant::now();
        for _ in 0..rounds {
            for _ in 0..2 {
                let filled = buffer.len();
                buffer.resize(filled + 1024 * 1024, 0);
                std::hint::black_box(&mut buffer);
                buffer.truncate(filled);
            }
        }
        let each = started.elapsed().as_secs_f64() * 1e6 / f64::from(rounds);
        println!("clearing a megabyte twice takes {each:.1} microseconds here: {:.2} ms per second at 100 wake-ups per second, {:.2} at 300", each * 100.0 / 1000.0, each * 300.0 / 1000.0);
    }

    /// Against a real PulseAudio server (CI starts one whose only output is a null sink): a tone
    /// played by another client arrives through Seam's capture, level and pitch intact.
    #[test]
    fn what_another_program_plays_is_captured() {
        if !required("SEAM_PULSE_TEST") {
            return;
        }
        let (mut capture, heard) = listen();
        assert!(capture.local_mute_unsupported());
        assert!(loudest_window(&heard.lock().unwrap()).0 < 0.001, "silence before anything plays");

        let client = Client::from_env(c"seam-test-player").unwrap();
        let params = protocol::PlaybackStreamParams {
            sample_spec: protocol::SampleSpec {
                format: protocol::SampleFormat::Float32Le,
                channels: CHANNELS as u8,
                sample_rate: SAMPLE_RATE,
            },
            channel_map: protocol::ChannelMap::stereo(),
            cvolume: Some(protocol::ChannelVolume::norm(CHANNELS as u8)),
            sink_name: Some(protocol::DEFAULT_SINK.to_owned()),
            ..Default::default()
        };
        let total_pairs = SAMPLE_RATE as usize * 2;
        let mut pair = 0usize;
        let source = move |buffer: &mut [u8]| {
            let mut written = 0;
            for frame in buffer.as_chunks_mut::<{ 4 * CHANNELS }>().0 {
                if pair >= total_pairs {
                    break;
                }
                let sample = tone(pair).to_le_bytes();
                frame[..4].copy_from_slice(&sample);
                frame[4..].copy_from_slice(&sample);
                pair += 1;
                written += frame.len();
            }
            written
        };
        let stream = block_on(client.create_playback_stream(params, source.as_playback_source())).unwrap();
        assert!(heard_tone(&heard), "the tone was not captured");
        let _ = block_on(stream.delete());
        capture.stop();
        let frozen = heard.lock().unwrap().len();
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(heard.lock().unwrap().len(), frozen, "a stopped capture delivers nothing");
    }

    /// Seam's own playout and Seam's own capture, end to end through a real sound server.
    #[test]
    fn seams_playout_reaches_the_sound_server_and_is_captured() {
        if !required("SEAM_PULSE_TEST") {
            return;
        }
        let (mut capture, heard) = listen();
        let mut playback = crate::playback::CpalPlayback::start().expect("playout starts on the test machine");
        let mut pair = 0usize;
        let started = Instant::now();
        for frame_index in 0..200u32 {
            let mut frame = [0.0f32; FRAME_FLOATS];
            for stereo in frame.as_chunks_mut::<CHANNELS>().0 {
                stereo.fill(tone(pair));
                pair += 1;
            }
            playback.write_frame(&frame).expect("a frame is accepted");
            // One frame every 10 ms, as the receiver's clock does it.
            let due = started + Duration::from_millis(10) * (frame_index + 1);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        assert!(heard_tone(&heard), "Seam's playout was not captured");
        // The whole two seconds, not one good moment: the tone covers 19 whole windows of 100 ms
        // and a part of two more.
        std::thread::sleep(Duration::from_millis(500));
        playback.stop();
        capture.stop();
        let all = windows(&heard.lock().unwrap());
        let clean = all.iter().filter(|(level, pitch)| (0.3..0.4).contains(level) && (pitch - TONE_HZ).abs() < 15.0).count();
        assert!(clean >= 18, "only {clean} clean windows of 100 ms out of 19: {all:?}");
    }
}
