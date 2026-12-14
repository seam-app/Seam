//! A loopback radio impairment relay. Only the mock hosts advertise its UDP port.
//! TCP retains byte order during stalls. UDP can arrive late, out of order, or never.

#[cfg(windows)]
#[path = "kernel_tcp.rs"]
mod kernel_tcp;

use seam_daemon::link_profile::{awdl_ready, burst_ready};
use super::{
    input_trace, Duration, Input, Instant, LatencySummary, MockHandle, NetworkProfile, Stage,
};
use anyhow::{ensure, Result};
use seam_daemon::mock::InjectedEvent;
use seam_daemon::{AudioState, Engine, MockAudioHandle};
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::sleep_until;

#[derive(Default)]
struct Traffic {
    packets: AtomicU64,
    copies: AtomicU64,
    bytes: AtomicU64,
    drops: AtomicU64,
    tcp_bytes: AtomicU64,
    tcp_recoveries: AtomicU64,
    audio_packets: AtomicU64,
    path2_packets: AtomicU64,
    path2_bytes: AtomicU64,
}

/// What the second network path between the two hosts is like (`SEAM_INPUT_PATH2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum SecondPath {
    /// A cable: nothing is ever late.
    Clean,
    /// The same radio as the first path: it is away at the same moments. The honest case in
    /// which a second address is not a second path.
    Same,
    /// Another radio with the same trouble at other times: the profile's clock runs 1.9 s
    /// ahead, so its bad stretches overlap those of the first path only in part.
    Shifted,
    /// A mild Wi-Fi band next to the profile's link: 0-10 ms jitter and 0.5% loss.
    W1,
}

impl SecondPath {
    pub fn from_env() -> Result<Option<Self>> {
        Ok(Some(match std::env::var("SEAM_INPUT_PATH2").as_deref() {
            Err(std::env::VarError::NotPresent) => return Ok(None),
            Ok("clean") => Self::Clean,
            Ok("same") => Self::Same,
            Ok("shifted") => Self::Shifted,
            Ok("w1") => Self::W1,
            _ => anyhow::bail!("SEAM_INPUT_PATH2 must be clean, same, shifted or w1"),
        }))
    }

    /// When a datagram handed to this path at `now` arrives, and whether it is lost.
    fn delivery(
        self,
        first: NetworkProfile,
        start: Instant,
        now: Instant,
        ordinal: u64,
        lane: u64,
    ) -> (Instant, bool) {
        match self {
            Self::Clean => (now, false),
            Self::W1 => NetworkProfile::W1.delivery(start, now, ordinal, lane + 8),
            Self::Same if first.weak() => first.delivery(start, now, ordinal, lane),
            Self::Shifted if first.weak() => {
                let ahead = Duration::from_millis(1_900);
                let clock = start.checked_sub(ahead).unwrap_or(start);
                first.delivery(clock, now, ordinal, lane + 8)
            }
            Self::Same | Self::Shifted => (resume_at(start, now), false),
        }
    }
}

struct Link {
    profile: NetworkProfile,
    second_path: Option<SecondPath>,
    owner_udp: SocketAddr,
    model: bool,
    #[cfg(windows)]
    sockets: Mutex<Option<std::net::TcpStream>>,
    start: Mutex<Instant>,
    reliable_workload: AtomicBool,
    joiner: Mutex<Option<SocketAddr>>,
    traffic: Traffic,
}

pub(super) struct Relay {
    pub addr: SocketAddr,
    link: Arc<Link>,
    _runtime: tokio::runtime::Runtime,
}

#[derive(Serialize)]
pub(super) struct Report {
    profile: NetworkProfile,
    scenario: &'static str,
    tcp_impairment: &'static str,
    #[cfg(windows)]
    kernel_tcp: kernel_tcp::Counters,
    #[cfg(windows)]
    ack_every_packet: bool,
    #[cfg(windows)]
    #[serde(skip_serializing_if = "Option::is_none")]
    segments: Option<kernel_tcp::Segments>,
    captures: usize,
    capture_rate_hz: f64,
    unrepaired_tail: usize,
    latency_us: LatencySummary,
    latency_p95_us: u64,
    /// Time spent waiting for a shared power-save stall to end.
    radio_wait_us: LatencySummary,
    /// For each modeled radio stall containing a capture, time from reopening
    /// until injection covers that capture. Ordered by stall, in microseconds.
    stall_recovery_us: Vec<u64>,
    /// Counterfactual ordered delivery from racing the measured reliable event with an ideal
    /// UDP copy on this radio (zero processing time, separate seeded loss stream).
    #[serde(skip_serializing_if = "Option::is_none")]
    ordered_udp_race_us: Option<LatencySummary>,
    injection_gap_us: LatencySummary,
    /// What a 60 Hz screen shows of the pointer. Motion scenarios only.
    #[serde(skip_serializing_if = "Option::is_none")]
    steadiness: Option<Steadiness>,
    /// Encrypted audio datagrams that crossed the relay and non-silent frames the sink played.
    audio_udp_packets: u64,
    audio_frames_played: usize,
    gaps_over_16ms: usize,
    gaps_over_33ms: usize,
    latency_over_16ms: usize,
    udp_packets: u64,
    udp_input_copies: u64,
    udp_bytes: u64,
    udp_drops: u64,
    tcp_bytes: u64,
    tcp_recoveries: u64,
    payload_kib_per_s: f64,
    /// The multipath prototype: the kind of second path and what crossed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    second_path: Option<SecondPath>,
    path2_packets: u64,
    path2_bytes: u64,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}/{} (TCP {}): {} captures ({:.1} Hz), {} unrepaired; latency p50/p99/max {:.0}/{:.0}/{:.0} us; gaps >16/33ms {}/{}; UDP {}/{} dropped, {} bytes; TCP {} bytes; {:.2} KiB/s",
            self.profile, self.scenario, self.tcp_impairment, self.captures, self.capture_rate_hz, self.unrepaired_tail,
            self.latency_us.p50_us, self.latency_us.p99_us, self.latency_us.max_us, self.gaps_over_16ms,
            self.gaps_over_33ms, self.udp_drops, self.udp_packets, self.udp_bytes, self.tcp_bytes, self.payload_kib_per_s)?;
        if let Some(s) = &self.steadiness {
            write!(f, "; 60 Hz frames {:.0}: frozen {:.2}, jumps {:.2}, worst {:.1} px, error rms {:.2} px, longest freeze {:.1} ms",
                s.frames, s.frozen_frames, s.jump_frames, s.worst_frame_px, s.frame_error_rms_px, s.longest_freeze_ms)?;
        }
        if self.audio_udp_packets > 0 {
            write!(f, "; audio {} packets, {} frames played", self.audio_udp_packets, self.audio_frames_played)?;
        }
        if let Some(kind) = self.second_path {
            write!(f, "; second path {kind:?}: {} packets, {} bytes", self.path2_packets, self.path2_bytes)?;
        }
        Ok(())
    }
}

/// The pointer as a 60 Hz screen shows it, compared with the motion that was captured.
/// Counts are averaged over four frame phases so that one lucky alignment cannot hide a freeze.
#[derive(Serialize, Debug, PartialEq)]
pub(super) struct Steadiness {
    frames: f64,
    /// Frames in which the pointer stood still while captured motion was still owed to it.
    frozen_frames: f64,
    /// Frames that moved the pointer more than twice the motion captured in a full frame.
    jump_frames: f64,
    worst_frame_px: f64,
    /// RMS difference between the movement shown and the movement captured in each frame.
    frame_error_rms_px: f64,
    longest_freeze_ms: f64,
}

const FRAME: Duration = Duration::from_micros(16_667);
const FRAME_PHASES: u32 = 4;

/// `captures` are one unit of motion each. `injections` are `(time, units)` in order.
fn steadiness(captures: &[Instant], injections: &[(Instant, f64)], period: Duration) -> Steadiness {
    let nominal = FRAME.as_secs_f64() / period.as_secs_f64();
    let end = injections.last().map_or(captures[captures.len() - 1], |i| {
        i.0.max(captures[captures.len() - 1])
    });
    let (mut frames, mut frozen, mut jumps) = (0u64, 0u64, 0u64);
    let (mut worst, mut squares, mut longest) = (0.0f64, 0.0f64, 0u64);
    for phase in 0..FRAME_PHASES {
        let mut edge = captures[0] + FRAME * phase / FRAME_PHASES;
        let (mut c, mut i) = (0, 0);
        while c < captures.len() && captures[c] <= edge {
            c += 1;
        }
        let mut shown_total = 0.0;
        while i < injections.len() && injections[i].0 <= edge {
            shown_total += injections[i].1;
            i += 1;
        }
        let mut run = 0u64;
        while edge < end {
            edge += FRAME;
            let before = c;
            while c < captures.len() && captures[c] <= edge {
                c += 1;
            }
            let mut shown = 0.0;
            while i < injections.len() && injections[i].0 <= edge {
                shown += injections[i].1;
                i += 1;
            }
            shown_total += shown;
            let captured = (c - before) as f64;
            let owed = c as f64 - shown_total;
            frames += 1;
            if shown == 0.0 && owed >= (nominal / 2.0).max(1.0) {
                frozen += 1;
                run += 1;
                longest = longest.max(run);
            } else {
                run = 0;
            }
            jumps += u64::from(shown > 2.0 * nominal + 1.0);
            worst = worst.max(shown);
            squares += (shown - captured).powi(2);
        }
    }
    let phases = f64::from(FRAME_PHASES);
    Steadiness {
        frames: frames as f64 / phases,
        frozen_frames: frozen as f64 / phases,
        jump_frames: jumps as f64 / phases,
        worst_frame_px: worst,
        frame_error_rms_px: (squares / frames.max(1) as f64).sqrt(),
        longest_freeze_ms: longest as f64 * FRAME.as_secs_f64() * 1000.0,
    }
}

/// A real Opus stream between the two mock hosts: 10 ms frames of a sine wave pushed into the
/// sender's in-memory capture, encoded, sent on the audio lane and played by the mock sink.
pub(super) struct AudioStream {
    stop: Arc<AtomicBool>,
    feeder: Option<std::thread::JoinHandle<()>>,
    sink: MockAudioHandle,
}

fn loud_frames(sink: &MockAudioHandle) -> usize {
    let mut loud = 0;
    sink.wait_for_played(Duration::ZERO, |frames| {
        loud = frames
            .iter()
            .filter(|f| f.iter().any(|s| s.abs() > 0.05))
            .count();
        true
    });
    loud
}

impl AudioStream {
    pub fn start(
        sender: &Engine,
        sender_mock: &MockHandle,
        sink: &Engine,
        sink_mock: &MockHandle,
    ) -> Result<Self> {
        sender.set_audio_output_host(Some(sink.snapshot().local.id))?;
        let (capture, playback) = (sender_mock.audio(), sink_mock.audio());
        super::wait_for("audio stream", || {
            sender.snapshot().audio.state == AudioState::Streaming
                && capture.is_capture_running()
                && playback.is_playback_running()
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let feeder = std::thread::Builder::new()
            .name("bench-audio-feed".into())
            .spawn(move || {
                let mut pcm = [0.0f32; seam_audio::FRAME_FLOATS];
                let mut sample = 0u64;
                let mut next = Instant::now();
                while !stopped.load(Ordering::Acquire) {
                    for pair in pcm.as_chunks_mut::<2>().0 {
                        let t = sample as f32 / 48_000.0;
                        pair.fill((std::f32::consts::TAU * 440.0 * t).sin() * 0.45);
                        sample += 1;
                    }
                    capture.push_capture_pcm(&pcm);
                    next += Duration::from_millis(10);
                    std::thread::sleep(next.saturating_duration_since(Instant::now()));
                }
            })?;
        let stream = Self {
            stop,
            feeder: Some(feeder),
            sink: playback,
        };
        super::wait_for("audible mock playback", || loud_frames(&stream.sink) > 0)?;
        Ok(stream)
    }
}

impl Drop for AudioStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
    }
}

/// The `awdl` profiles: a session from 0.3 s to 2.4 s of every scenario (a real one lasts 11 to
/// 99 s), calm before and after. `awdl-long` adds the rare long absences in the cycles that
/// start at 1.34 s and 1.86 s (420 ms and 300 ms). Microseconds since the scenario started.
const AWDL_SESSION_US: std::ops::Range<u64> = 300_000..2_400_000;
const AWDL_LONG_US: std::ops::Range<u64> = 1_340_000..2_380_000;

// Both lanes stop for the same two 100 ms windows in every scenario. A slower source
// must not encounter an extra outage simply because its last few captures arrive late.
fn resume_at(start: Instant, at: Instant) -> Instant {
    let elapsed = (at - start).as_micros() as u64;
    if elapsed >= 2_800_000 {
        return at;
    }
    let phase = elapsed % 1_400_000;
    if (450_000..550_000).contains(&phase) {
        // One instant for the whole stall, so that the relay releases its queue in order.
        start + Duration::from_micros(elapsed - phase + 550_000)
    } else {
        at
    }
}

impl NetworkProfile {
    fn weak(self) -> bool {
        matches!(self, Self::W1 | Self::W2 | Self::W3 | Self::Scan | Self::Bursts | Self::Awdl | Self::AwdlLong)
    }

    fn radio_ready(self, start: Instant, at: Instant) -> Instant {
        match self {
            Self::Clean | Self::W1 | Self::W3 => at,
            Self::Bursts => burst_ready(start, at),
            Self::Awdl => awdl_ready(start, at, &AWDL_SESSION_US, &(0..0)),
            Self::AwdlLong => awdl_ready(start, at, &AWDL_SESSION_US, &AWDL_LONG_US),
            Self::Scan => {
                let elapsed = at.duration_since(start).as_micros() as u64;
                let phase = elapsed % 1_000_000;
                let scan = [400_000, 435_000, 470_000]
                    .into_iter()
                    .find(|offset| (*offset..*offset + 25_000).contains(&phase));
                let blocked = scan.map_or_else(
                    || 8_000u64.saturating_sub(phase % 100_000),
                    |offset| offset + 25_000 - phase,
                );
                at + Duration::from_micros(blocked)
            }
            _ => resume_at(start, at),
        }
    }

    /// One decision per UDP datagram or TCP proxy read in the weak profiles. Each direction
    /// has its own deterministic sequence. The propagation delay applies to both directions.
    fn delivery(self, start: Instant, now: Instant, ordinal: u64, lane: u64) -> (Instant, bool) {
        let random = noise(17 + ordinal * 13 + lane * 3);
        let (delay_us, lost) = match self {
            Self::W1 => ((random >> 16) % 10_001, random % 1000 < 5),
            // A 4 ms round trip and no loss: the radio holds packets, it does not drop them.
            Self::Bursts | Self::Awdl | Self::AwdlLong => (2_000, false),
            Self::W2 | Self::Scan => {
                let burst = (now - start).as_millis() % 400 < 100;
                (
                    if burst { (random >> 16) % 30_001 } else { 0 },
                    random % 100 < 2,
                )
            }
            Self::W3 => {
                // One interior burst per 80 packets, exactly 12 lost in three blocks.
                let block = (ordinal - 1) / 80;
                let len = 3 + block % 3;
                let first = 1 + noise(block + lane) % (79 - len);
                let lost = (first..first + len).contains(&((ordinal - 1) % 80));
                (
                    20_000 + if ordinal.is_multiple_of(11) { 8_000 } else { 0 },
                    lost,
                )
            }
            _ => unreachable!("weak profile"),
        };
        let arrival = now + Duration::from_micros(delay_us);
        (
            self.radio_ready(start, now)
                .max(self.radio_ready(start, arrival)),
            lost,
        )
    }
}

// Read ahead while an earlier chunk is in flight. Serial sleeps in a read/write loop would
// charge every chunk the entire one-way delay again, even on a lossless pipelined stream.
async fn weak_stream(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    link: &Link,
    lane: u64,
) -> std::io::Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(Instant, Vec<u8>)>(128);
    let read = async move {
        let mut epoch = None;
        let mut ordinal = 0;
        let mut buf = [0; 8192];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            let start = *link.start.lock().expect("relay clock");
            if epoch != Some(start) {
                ordinal = 0;
                epoch = Some(start);
            }
            ordinal += 1;
            let (mut due, lost) = link.profile.delivery(start, Instant::now(), ordinal, lane);
            if lost {
                // An explicit RTO sensitivity model. The proxy sees encrypted byte chunks,
                // whereas kernel segment boundaries, retransmissions and ACKs are invisible.
                due = link
                    .profile
                    .radio_ready(start, due + Duration::from_millis(200));
                link.traffic.tcp_recoveries.fetch_add(1, Ordering::Relaxed);
            }
            if tx.send((due, buf[..n].to_vec())).await.is_err() {
                return Ok(());
            }
        }
    };
    let write = async move {
        while let Some((due, bytes)) = rx.recv().await {
            if due > Instant::now() {
                sleep_until(due.into()).await;
            }
            writer.write_all(&bytes).await?;
            link.traffic
                .tcp_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        writer.shutdown().await
    };
    tokio::try_join!(read, write)?;
    Ok(())
}

async fn stream(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    link: Arc<Link>,
    lane: u64,
) -> std::io::Result<()> {
    if link.profile.weak() && link.model {
        return weak_stream(reader, writer, &link, lane).await;
    }
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return writer.shutdown().await;
        }
        if !link.profile.weak() && link.profile != NetworkProfile::Clean {
            let start = *link.start.lock().expect("relay clock");
            let now = Instant::now();
            let at = resume_at(start, now);
            if at > now {
                sleep_until(at.into()).await;
            }
        }
        writer.write_all(&buf[..n]).await?;
        link.traffic
            .tcp_bytes
            .fetch_add(n as u64, Ordering::Relaxed);
    }
}

async fn tcp(listener: TcpListener, owner: SocketAddr, link: Arc<Link>) -> std::io::Result<()> {
    loop {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(owner).await?;
        client.set_nodelay(true)?;
        server.set_nodelay(true)?;
        #[cfg(windows)]
        let client = {
            // Retain the most recently established relay connection (join is followed by member).
            let client = client.into_std()?;
            *link.sockets.lock().expect("relay TCP sockets") = Some(client.try_clone()?);
            TcpStream::from_std(client)?
        };
        let (cr, cw) = client.into_split();
        let (sr, sw) = server.into_split();
        tokio::spawn(stream(cr, sw, link.clone(), 3));
        tokio::spawn(stream(sr, cw, link.clone(), 4));
    }
}

fn noise(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

// The same source pause reaches the sink later by the one-way latency. Match pauses by
// the capture ordinals delivered in this injection, even after several lost datagrams.
fn active_gap(
    injection_gap: Duration,
    captures: std::ops::Range<usize>,
    pauses: &[(usize, Duration)],
) -> Duration {
    let idle = pauses
        .iter()
        .filter(|(i, _)| captures.contains(i))
        .map(|(_, d)| *d)
        .sum();
    injection_gap.saturating_sub(idle)
}

async fn udp(socket: UdpSocket, owner: SocketAddr, link: Arc<Link>) -> std::io::Result<()> {
    let mut pending = BinaryHeap::new();
    // Datagrams released at the same instant leave in the order they came in, as a radio
    // queue would send them. Without the counter the heap would order them by ciphertext.
    let mut queued = 0u64;
    let mut buf = [0; 2048];
    // Forward motion, keepalive, reverse UDP, TCP (3/4), forward copies (5), audio each way (6/7).
    let mut index = [0u64; 8];
    // Audio leaves each host from its own socket. Its session ID names the direction.
    let mut sessions: HashMap<[u8; 4], SocketAddr> = HashMap::new();
    let mut epoch = *link.start.lock().expect("relay clock");
    loop {
        let due = pending.peek().map(|Reverse((at, _, _, _))| *at);
        tokio::select! {
            biased;
            _ = async { if let Some(at) = due { sleep_until(at).await; } }, if due.is_some() => {
                let Reverse((_, _, dst, bytes)): Reverse<(_, u64, SocketAddr, Vec<u8>)> = pending.pop().unwrap();
                socket.send_to(&bytes, dst).await?;
            }
            result = socket.recv_from(&mut buf) => {
                let (len, src) = result?;
                let Some(joiner) = *link.joiner.lock().expect("relay endpoint") else { continue };
                if len < 5 { continue; }
                let session: [u8; 4] = buf[..4].try_into().unwrap();
                let known = src == joiner || src == owner;
                let dst = if src == joiner { owner } else if src == owner { joiner }
                    else if buf[4] != 0 {
                        let Some(dst) = sessions.get(&session) else { continue };
                        *dst
                    } else { continue };
                if known { sessions.insert(session, dst); }
                let start = *link.start.lock().expect("relay clock");
                if start != epoch { index = [0; 8]; epoch = start; }
                let now = Instant::now();
                // Exclusive workloads distinguish encrypted copies from equally sized motion.
                let class = if !known {
                        link.traffic.audio_packets.fetch_add(1, Ordering::Relaxed);
                        if dst == owner { 6 } else { 7 }
                    } else if src == owner { 2 } else if len == 36 { 1 }
                    else if link.reliable_workload.load(Ordering::Relaxed) {
                        link.traffic.copies.fetch_add(1, Ordering::Relaxed);
                        5
                    } else { 0 };
                index[class] += 1;
                let ordinal = index[class];
                let duplicate = link.profile == NetworkProfile::Duplicate && class == 0 && ordinal.is_multiple_of(8);
                for copy in 0..=u64::from(duplicate) {
                    let at = now + Duration::from_millis(copy);
                    let mut due = at;
                    link.traffic.packets.fetch_add(1, Ordering::Relaxed);
                    link.traffic.bytes.fetch_add(len as u64, Ordering::Relaxed);
                    if link.profile.weak() {
                        let (arrival, lost) = link.profile.delivery(start, at, ordinal, class as u64);
                        if lost {
                            link.traffic.drops.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        due = arrival;
                    } else if link.profile != NetworkProfile::Clean {
                        let t = (at - start).as_millis() as u64;
                        let random = noise(17 + ordinal * 13 + class as u64 * 3 + copy);
                        if random % 100 < 1 + (t / 500) % 3 {
                            link.traffic.drops.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        if t % 400 < 100 {
                            due += Duration::from_micros((random >> 16) % 30_001);
                        }
                        due = resume_at(start, due).max(resume_at(start, at));
                    }
                    if due <= Instant::now() && pending.is_empty() {
                        socket.send_to(&buf[..len], dst).await?;
                    } else {
                        queued += 1;
                        pending.push(Reverse((due.into(), queued, dst, buf[..len].to_vec())));
                    }
                }
            }
        }
    }
}

/// The second path: datagrams between the two hosts' own UDP sockets, shaped by its kind.
async fn udp_second_path(socket: UdpSocket, kind: SecondPath, link: Arc<Link>) -> std::io::Result<()> {
    let mut pending = BinaryHeap::new();
    let mut queued = 0u64;
    let mut buf = [0; 2048];
    // One count per direction, restarted with every scenario like the first path's.
    let mut index = [0u64; 2];
    let mut epoch = *link.start.lock().expect("relay clock");
    loop {
        let due = pending.peek().map(|Reverse((at, _, _, _))| *at);
        tokio::select! {
            biased;
            _ = async { if let Some(at) = due { sleep_until(at).await; } }, if due.is_some() => {
                let Reverse((_, _, dst, bytes)): Reverse<(_, u64, SocketAddr, Vec<u8>)> = pending.pop().unwrap();
                socket.send_to(&bytes, dst).await?;
            }
            result = socket.recv_from(&mut buf) => {
                let (len, src) = result?;
                let Some(joiner) = *link.joiner.lock().expect("relay endpoint") else { continue };
                let (dst, direction) = if src == joiner { (link.owner_udp, 0) }
                    else if src == link.owner_udp { (joiner, 1) }
                    else { continue };
                let start = *link.start.lock().expect("relay clock");
                if start != epoch { index = [0; 2]; epoch = start; }
                index[direction] += 1;
                link.traffic.path2_packets.fetch_add(1, Ordering::Relaxed);
                link.traffic.path2_bytes.fetch_add(len as u64, Ordering::Relaxed);
                let now = Instant::now();
                // Lanes 0 and 2 are the first path's forward motion and reverse traffic.
                let (arrival, lost) =
                    kind.delivery(link.profile, start, now, index[direction], direction as u64 * 2);
                if lost { continue; }
                if arrival <= Instant::now() && pending.is_empty() {
                    socket.send_to(&buf[..len], dst).await?;
                } else {
                    queued += 1;
                    pending.push(Reverse((tokio::time::Instant::from(arrival), queued, dst, buf[..len].to_vec())));
                }
            }
        }
    }
}

impl Relay {
    pub fn start(
        owner: SocketAddr,
        owner_udp: SocketAddr,
        profile: NetworkProfile,
        second_path: Option<(std::net::UdpSocket, SecondPath)>,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let (listener, socket) = runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let socket = UdpSocket::bind("127.0.0.1:0").await?;
            Ok::<_, std::io::Error>((listener, socket))
        })?;
        let addr = listener.local_addr()?;
        input_trace::LOOPBACK_RELAY_PORT.store(socket.local_addr()?.port(), Ordering::Relaxed);
        let model = match std::env::var("SEAM_INPUT_TCP").as_deref() {
            Ok("model") => true,
            Ok("kernel") | Err(std::env::VarError::NotPresent) => false,
            _ => anyhow::bail!("SEAM_INPUT_TCP must be kernel or model"),
        };
        #[cfg(not(windows))]
        ensure!(
            !profile.weak() || model,
            "kernel impairment requires the Windows packet shim"
        );
        let link = Arc::new(Link {
            profile,
            second_path: second_path.as_ref().map(|(_, kind)| *kind),
            owner_udp,
            model,
            #[cfg(windows)]
            sockets: Mutex::new(None),
            start: Mutex::new(Instant::now()),
            reliable_workload: Default::default(),
            joiner: Mutex::new(None),
            traffic: Traffic::default(),
        });
        runtime.spawn(tcp(listener, owner, link.clone()));
        runtime.spawn(udp(socket, owner_udp, link.clone()));
        if let Some((socket, kind)) = second_path {
            socket.set_nonblocking(true)?;
            let link = link.clone();
            runtime.spawn(async move {
                udp_second_path(UdpSocket::from_std(socket)?, kind, link).await
            });
        }
        Ok(Self {
            addr,
            link,
            _runtime: runtime,
        })
    }

    pub fn set_joiner(&self, addr: SocketAddr) {
        *self.link.joiner.lock().expect("relay endpoint") = Some(addr);
    }

    pub fn measure(
        &self,
        source: &MockHandle,
        target: &MockHandle,
        audio: Option<&AudioStream>,
    ) -> Result<Vec<Report>> {
        #[cfg(windows)]
        let client = self
            .link
            .sockets
            .lock()
            .expect("relay TCP sockets")
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing relay socket"))?;
        #[cfg(windows)]
        let tcp_source = input_trace::LOOPBACK_TCP_SOURCE
            .lock()
            .expect("mock source socket")
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing source socket"))?;
        #[cfg(windows)]
        let ack_every_packet = match std::env::var("SEAM_INPUT_ACK_EVERY_PACKET").as_deref() {
            Ok("1") => true,
            Ok("0") | Err(std::env::VarError::NotPresent) => false,
            _ => anyhow::bail!("SEAM_INPUT_ACK_EVERY_PACKET must be 0 or 1"),
        };
        #[cfg(windows)]
        {
            ensure!(
                tcp_source.local_addr()? == client.peer_addr()?
                    && tcp_source.peer_addr()? == client.local_addr()?,
                "relay TCP tuple mismatch"
            );
            if ack_every_packet {
                kernel_tcp::ack_every_packet(&client)?;
                kernel_tcp::ack_every_packet(&tcp_source)?;
            }
        }
        #[cfg(windows)]
        let shim = if self.link.profile.weak() && !self.link.model {
            Some(kernel_tcp::Shim::start(
                &client,
                self.link.clone(),
                self._runtime.handle(),
            )?)
        } else {
            None
        };
        let mut reports = Vec::new();
        let only = std::env::var("SEAM_INPUT_SCENARIO").ok();
        for (name, input, count, ms) in [
            ("motion_1000hz", Input::Motion, 3200, 1),
            ("motion_125hz", Input::Motion, 400, 8),
            ("motion_stop_start", Input::MotionBursts, 2048, 1),
            ("keys", Input::Keys, 800, 4),
            ("buttons", Input::Buttons, 800, 4),
            ("scroll", Input::Scroll, 800, 4),
        ] {
            if only.as_deref().is_some_and(|scenario| scenario != name) {
                continue;
            }
            #[cfg(windows)]
            let kernel_before = kernel_tcp::Counters::read(&tcp_source, &client)?;
            #[cfg(windows)]
            if let Some(shim) = &shim {
                shim.reset();
            }
            let traffic = &self.link.traffic;
            let start = Instant::now();
            self.link.reliable_workload.store(!input.motion(), Ordering::Relaxed);
            *self.link.start.lock().expect("relay clock") = start;
            let counters = [
                &traffic.packets,
                &traffic.bytes,
                &traffic.drops,
                &traffic.tcp_bytes,
                &traffic.tcp_recoveries,
                &traffic.copies,
                &traffic.audio_packets,
                &traffic.path2_packets,
                &traffic.path2_bytes,
            ];
            let before = counters.map(|c| c.load(Ordering::Relaxed));
            if let Some(audio) = audio {
                audio.sink.clear_played();
            }
            target.clear_injected();
            input_trace::start(count);
            let period = Duration::from_millis(ms);
            let mut next = Instant::now();
            for i in 0..count {
                if input.pause_before(i) {
                    next = Instant::now() + Duration::from_millis(16);
                }
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                next = (next + period).max(Instant::now() + period / 2);
                input_trace::mark(Stage::Capture, 0);
                ensure!(source.emit(input.event(i)), "{name}: rejected capture");
            }
            // A common observation window includes the largest modeled RTO plus radio stall.
            std::thread::sleep(Duration::from_millis(400));
            // A real timeout can exceed the common 400 ms observation window.
            // Keep capture-to-injection timestamps for the isolated final release too.
            #[cfg(windows)]
            if shim.is_some() && !input.motion() {
                ensure!(
                    target
                        .wait_for_injected(Duration::from_secs(8), |ev| input.delivered(ev, count)),
                    "{name}: kernel TCP drain timed out"
                );
            }
            let marks = input_trace::finish();
            #[cfg(windows)]
            let kernel_tcp = kernel_tcp::Counters::read(&tcp_source, &client)?.since(kernel_before);
            #[cfg(windows)]
            let segments = shim.as_ref().map(|shim| shim.report()).transpose()?;
            let elapsed = start.elapsed();
            let [udp_packets, udp_bytes, udp_drops, tcp_bytes, tcp_recoveries, udp_input_copies, audio_udp_packets, path2_packets, path2_bytes] =
                std::array::from_fn(|i| counters[i].load(Ordering::Relaxed) - before[i]);
            let audio_frames_played = audio.map_or(0, |a| loud_frames(&a.sink));
            ensure!(
                audio.is_none() || (audio_udp_packets > 0 && audio_frames_played > 0),
                "{name}: the audio stream did not run"
            );
            let capture = &marks[Stage::Capture as usize];
            let inject = &marks[Stage::Inject as usize];
            let events = target.injected();
            ensure!(
                capture.len() == count && events.len() == inject.len(),
                "{name}: trace mismatch"
            );
            if !input.motion() {
                ensure!(
                    input.delivered(&events, count),
                    "{name}: reliable transitions changed"
                );
            }
            let mut total = Vec::with_capacity(count);
            let mut gaps = Vec::new();
            let pauses: Vec<_> = (1..count)
                .filter(|&i| input.pause_before(i))
                .map(|i| (i, (capture[i].1 - capture[i - 1].1).saturating_sub(period)))
                .collect();
            let mut first = 0;
            let mut stall_recovery_us = Vec::new();
            let mut last_open = None;
            for (j, &(delta, at)) in inject.iter().enumerate() {
                let n = if input.motion() {
                    ensure!(
                        matches!(events[j], InjectedEvent::MoveRel { dx, dy: 0.0 }
                            if dx == delta as f64 && delta > 0 && delta <= count as u64),
                        "{name}: invalid injected displacement"
                    );
                    delta as usize
                } else {
                    1
                };
                let end = first + n;
                ensure!(
                    end <= count && capture[end - 1].1 <= at,
                    "{name}: injection ahead of capture"
                );
                if j > 0 {
                    gaps.push(
                        active_gap(at - inject[j - 1].1, first..end, &pauses).as_micros() as u64,
                    );
                }
                total.extend(
                    capture[first..end]
                        .iter()
                        .map(|(_, start)| (at - *start).as_micros() as u64),
                );
                for &(_, sent) in &capture[first..end] {
                    let open = self.link.profile.radio_ready(start, sent);
                    let window = (open - start).as_micros();
                    if open > sent && last_open != Some(window) {
                        stall_recovery_us
                            .push(at.saturating_duration_since(open).as_micros() as u64);
                        last_open = Some(window);
                    }
                }
                first = end;
            }
            ensure!(udp_packets > 0 && tcp_bytes > 0, "{name}: relay bypassed");
            ensure!(first > 0, "{name}: no injected input");
            let unrepaired_tail = count - first;
            let radio_wait = capture
                .iter()
                .map(|&(_, at)| (self.link.profile.radio_ready(start, at) - at).as_micros() as u64)
                .collect::<Vec<_>>();
            let ordered_udp_race_us =
                (self.link.model && self.link.profile.weak() && !input.motion()).then(|| {
                    let mut preceding = start;
                    let mut samples = Vec::with_capacity(count);
                    for (i, (&(_, sent), &(_, injected))) in capture.iter().zip(inject).enumerate()
                    {
                        let (copy, lost) = self.link.profile.delivery(start, sent, i as u64 + 1, 5);
                        let first = if lost { injected } else { injected.min(copy) };
                        preceding = preceding.max(first);
                        samples.push((preceding - sent).as_micros() as u64);
                    }
                    LatencySummary::from_samples(&samples)
                });
            reports.push(Report {
                profile: self.link.profile,
                scenario: name,
                stall_recovery_us,
                tcp_impairment: if !self.link.profile.weak() {
                    if self.link.profile == NetworkProfile::Clean {
                        "none"
                    } else {
                        "stream_stalls"
                    }
                } else if self.link.model {
                    "stream_rto_model"
                } else {
                    "kernel_segments"
                },
                #[cfg(windows)]
                kernel_tcp,
                #[cfg(windows)]
                ack_every_packet,
                #[cfg(windows)]
                segments,
                captures: count,
                capture_rate_hz: (count - 1) as f64
                    / (capture[count - 1].1 - capture[0].1).as_secs_f64(),
                unrepaired_tail,
                latency_us: LatencySummary::from_samples(&total),
                latency_p95_us: {
                    let mut sorted = total.clone();
                    sorted.sort_unstable();
                    sorted[(sorted.len() * 95 / 100).min(sorted.len() - 1)]
                },
                radio_wait_us: LatencySummary::from_samples(&radio_wait),
                ordered_udp_race_us,
                injection_gap_us: LatencySummary::from_samples(&gaps),
                steadiness: input.motion().then(|| {
                    let captures: Vec<_> = capture.iter().map(|c| c.1).collect();
                    let injections: Vec<_> = inject.iter().map(|&(delta, at)| (at, delta as f64)).collect();
                    steadiness(&captures, &injections, period)
                }),
                audio_udp_packets,
                audio_frames_played,
                gaps_over_16ms: gaps.iter().filter(|&&v| v > 16_000).count(),
                gaps_over_33ms: gaps.iter().filter(|&&v| v > 33_000).count(),
                latency_over_16ms: total.iter().filter(|&&v| v > 16_000).count(),
                udp_packets,
                udp_input_copies,
                udp_bytes,
                udp_drops,
                tcp_bytes,
                tcp_recoveries,
                payload_kib_per_s: (udp_bytes + tcp_bytes + path2_bytes) as f64
                    / 1024.0
                    / elapsed.as_secs_f64(),
                second_path: self.link.second_path,
                path2_packets,
                path2_bytes,
            });
            if unrepaired_tail > 0 {
                // A reliable event carries the current motion checkpoint. Settle it outside the next trace.
                for i in 0..2 {
                    ensure!(source.emit(Input::Keys.event(i)), "checkpoint rejected");
                }
                ensure!(
                    target.wait_for_injected(Duration::from_secs(2), |ev| ev
                        .last()
                        .is_some_and(|e| Input::Keys.matches(1, e))
                        && Input::Motion.delivered(ev, count)),
                    "missing reliable motion checkpoint"
                );
            }
        }
        ensure!(!reports.is_empty(), "unknown SEAM_INPUT_SCENARIO");
        Ok(reports)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        input_trace::LOOPBACK_RELAY_PORT.store(0, Ordering::Relaxed);
        #[cfg(windows)]
        input_trace::LOOPBACK_TCP_SOURCE
            .lock()
            .expect("mock source socket")
            .take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steadiness_counts_a_freeze_and_the_jump_that_ends_it() {
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let captures: Vec<_> = (0..=200).map(ms).collect();
        // Delivered at once every millisecond, except for 50 ms that arrive together at 100 ms.
        let even: Vec<_> = (0..=200).map(|n| (ms(n), 1.0)).collect();
        let smooth = steadiness(&captures, &even, Duration::from_millis(1));
        assert_eq!((smooth.frozen_frames, smooth.jump_frames), (0.0, 0.0));
        assert!(smooth.frame_error_rms_px < 1.0 && smooth.worst_frame_px < 18.0);

        let stalled: Vec<_> = (0..=200)
            .filter(|n| !(50..100).contains(n))
            .map(|n| (ms(n), if n == 100 { 51.0 } else { 1.0 }))
            .collect();
        let rough = steadiness(&captures, &stalled, Duration::from_millis(1));
        assert!((2.0..=3.0).contains(&rough.frozen_frames), "{rough:?}");
        assert_eq!(rough.jump_frames, 1.0);
        assert!(rough.worst_frame_px > 51.0 && rough.longest_freeze_ms > 33.0);
        assert!(rough.frame_error_rms_px > 5.0);
    }

    #[test]
    fn bursts_hold_packets_in_episodes_and_leave_the_rest_alone() {
        let start = Instant::now();
        let ready = |ms: u64| {
            let at = start + Duration::from_millis(ms);
            (NetworkProfile::Bursts.radio_ready(start, at) - start).as_millis() as u64
        };
        // Calm, first dwell (80 ms), back for 55 ms, second dwell (65 ms).
        assert_eq!([ready(0), ready(299), ready(300), ready(379)], [0, 299, 380, 380]);
        assert_eq!([ready(380), ready(434), ready(435), ready(499), ready(500)], [380, 434, 500, 500, 500]);
        // Calm between episodes, and the next episode has the same shape.
        assert_eq!([ready(3_300), ready(5_000), ready(5_800)], [3_300, 5_000, 5_880]);
        // Over one episode: holds of 60 to 95 ms and a single long one, about 4 in 10 ms open.
        let (mut open, mut longest, mut long_holds) = (0, 0, 0);
        for ms in 300..3_300 {
            let wait = ready(ms) - ms;
            open += u64::from(wait == 0);
            longest = longest.max(wait);
            long_holds += u64::from(wait > 95 && ready(ms - 1) == ms - 1);
        }
        assert!((1_100..=1_300).contains(&open), "{open}");
        assert_eq!((longest, long_holds), (250, 1));
        let (due, lost) = NetworkProfile::Bursts.delivery(start, start, 1, 0);
        assert_eq!((due - start, lost), (Duration::from_millis(2), false));
    }

    #[test]
    fn awdl_leaves_twice_per_cycle_inside_a_session_and_is_calm_outside() {
        let start = Instant::now();
        let ready = |ms: u64| {
            let at = start + Duration::from_millis(ms);
            (NetworkProfile::Awdl.radio_ready(start, at) - start).as_millis() as u64
        };
        // Calm, the first absence (80 ms), open, the second one half a cycle later (65 ms).
        assert_eq!([ready(0), ready(299), ready(300), ready(379), ready(380)], [0, 299, 380, 380, 380]);
        assert_eq!([ready(559), ready(560), ready(624), ready(625)], [559, 625, 625, 625]);
        // The session ends at 2.4 s; the rest of the scenario is calm.
        assert_eq!([ready(2_400), ready(2_900), ready(5_000)], [2_400, 2_900, 5_000]);
        let (mut holds, mut longest, mut open) = (0, 0, 0);
        for ms in 300..2_400 {
            let wait = ready(ms) - ms;
            open += u64::from(wait == 0);
            longest = longest.max(wait);
            holds += u64::from(wait > 0 && ready(ms - 1) == ms - 1);
        }
        // About four absences a second, of 60 to 100 ms; the radio is there 7 ms in 10.
        assert_eq!((holds, longest), (9, 100));
        assert!((1_400..=1_500).contains(&open), "{open}");
        let (due, lost) = NetworkProfile::Awdl.delivery(start, start, 1, 0);
        assert_eq!((due - start, lost), (Duration::from_millis(2), false));
    }

    #[test]
    fn awdl_long_is_the_same_session_with_two_long_absences() {
        let start = Instant::now();
        let ready = |profile: NetworkProfile, ms: u64| {
            let at = start + Duration::from_millis(ms);
            (profile.radio_ready(start, at) - start).as_millis() as u64
        };
        // Identical to `awdl` until the long stretch starts, and calm after the session.
        for ms in (0..1_340).chain(2_380..5_000) {
            assert_eq!(ready(NetworkProfile::AwdlLong, ms), ready(NetworkProfile::Awdl, ms), "{ms}");
        }
        // One absence of 420 ms, then one of 300 ms, each at the start of its cycle.
        let long = |ms| ready(NetworkProfile::AwdlLong, ms);
        assert_eq!([long(1_340), long(1_759), long(1_760), long(1_859)], [1_760, 1_760, 1_760, 1_859]);
        assert_eq!([long(1_860), long(2_159), long(2_160), long(2_379)], [2_160, 2_160, 2_160, 2_379]);
        let (due, lost) = NetworkProfile::AwdlLong.delivery(start, start, 1, 0);
        assert_eq!((due - start, lost), (Duration::from_millis(2), false));
    }

    #[test]
    fn scan_includes_open_gaps_between_dwells() {
        let start = Instant::now();
        for (ms, expected) in [
            (102, 108),
            (409, 425),
            (430, 430),
            (440, 460),
            (1469, 1469),
        ] {
            let at = start + Duration::from_millis(ms);
            assert_eq!(
                NetworkProfile::Scan.radio_ready(start, at),
                start + Duration::from_millis(expected)
            );
        }
    }

    #[test]
    fn congested_profile_loses_bursts_and_can_reverse_arrival_order() {
        let now = Instant::now();
        let mut lengths = Vec::new();
        let mut run = 0;
        for ordinal in 1..=240 {
            let (_, lost) = NetworkProfile::W3.delivery(now, now, ordinal, 0);
            if lost {
                run += 1;
            } else if run > 0 {
                lengths.push(run);
                run = 0;
            }
        }
        assert_eq!(lengths, [3, 4, 5]);
        let (older, _) = NetworkProfile::W3.delivery(now, now, 11, 0);
        let (newer, _) = NetworkProfile::W3.delivery(now, now + Duration::from_millis(2), 12, 0);
        assert!(newer < older);
        assert_eq!(newer - now, Duration::from_millis(22));
    }

    #[test]
    fn a_power_save_freeze_spanning_a_pause_is_still_visible() {
        let ms = Duration::from_millis;
        let pauses = [(32, ms(15)), (64, ms(15))];
        assert_eq!(active_gap(ms(100), 31..66, &pauses), ms(70));
        assert_eq!(active_gap(ms(17), 32..33, &pauses), ms(2));
        assert_eq!(active_gap(ms(17), 33..34, &pauses), ms(17));
    }

    #[test]
    fn slower_sources_encounter_the_same_two_radio_outages() {
        let start = Instant::now();
        for (ms, release) in [
            (449, 449),
            (450, 550),
            (549, 550),
            (550, 550),
            (1850, 1950),
            (1949, 1950),
            (3250, 3250),
        ] {
            assert_eq!(
                resume_at(start, start + Duration::from_millis(ms)),
                start + Duration::from_millis(release)
            );
        }
    }
}
