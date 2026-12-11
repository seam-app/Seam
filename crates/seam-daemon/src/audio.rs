//! Real-time Space audio streaming manager (`AudioManager`).
//!
//! Coordinates system audio capture/encoding (`seam-audio-tx` thread) and multi-source
//! decoding/jitter-buffering/mixing/playback (`seam-audio-rx` thread) over `seam-net`'s
//! encrypted `DatagramLane::Audio` UDP lane. Never touches input hook or injection threads.

mod diagnostics;
use diagnostics::{DelayLog, Sample};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use seam_audio::codec::AudioEncoder;
use seam_audio::jitter::SourceJitterStats;
use seam_audio::mixer::AudioMixer;
use seam_audio::packet::{
    AudioPacket, AUDIO_HEADER_LEN, FLAG_FEC_ENABLED, FLAG_TIMING_REPORT, FLAG_SILENCE_END,
};
use seam_audio::silence::{SilenceDecision, SilenceDetector};
use seam_audio::{
    AudioBackend, AudioError, CaptureStream, DEFAULT_BITRATE_BPS, FRAME_FLOATS, FRAME_MS,
    MAX_OPUS_PACKET_BYTES,
};
use seam_net::{DatagramLane, NetNode, PeerHandle};
use seam_proto::HostId;
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use crate::types::EngineEvent;

/// High-level live state of Seam audio streaming for this host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AudioState {
    #[default]
    Off,
    Streaming,
    Receiving,
    Waiting,
    PermissionNeeded,
    NeedsUdp,
    Error,
}

/// Live metrics for one remote audio source currently feeding this sink host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSourceSnapshot {
    pub host_id: HostId,
    pub name: String,
    pub active: bool,
    pub latency_ms: f64,
    pub jitter_ms: f64,
    pub loss_percent: f64,
}

/// CamelCase audio subsystem snapshot embedded in [`crate::Snapshot::audio`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioSnapshot {
    pub output_host: Option<HostId>,
    pub send_enabled: bool,
    #[serde(default)]
    pub local_mute_unsupported: bool,
    pub state: AudioState,
    pub latency_ms: Option<f64>,
    pub sources: Vec<AudioSourceSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Default for AudioSnapshot {
    fn default() -> Self {
        Self {
            output_host: None,
            send_enabled: true,
            local_mute_unsupported: false,
            state: AudioState::Off,
            latency_ms: None,
            sources: Vec::new(),
            error: None,
        }
    }
}

enum RxCmd {
    Packet {
        from: HostId,
        pkt: AudioPacket,
        arrived: Instant,
    },
    RemoveSource(HostId),
    Stop,
}

struct TxWorker {
    stream_id: u16,
    last_report: Option<(u32, Instant)>,
    sink_id: HostId,
    sink_conn_id: u64,
    stop: Arc<AtomicBool>,
    capture: Box<dyn CaptureStream>,
    reported_mute_unsupported: bool,
    thread: Option<JoinHandle<()>>,
}

impl TxWorker {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = &self.thread {
            worker.thread().unpark();
        }
        self.capture.stop();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct RxWorker {
    cmd_tx: flume::Sender<RxCmd>,
    reporter: JoinHandle<()>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

struct PlayoutStats {
    per_source: Vec<(HostId, SourceJitterStats)>,
    playback_ms: f64,
    fifo_ms: f64,
    expired_pairs: u64,
    mix_us: u64,
    request_pairs: usize,
}

impl RxWorker {
    fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.cmd_tx.try_send(RxCmd::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = self.reporter.join();
    }
}

struct AudioInner {
    in_space: bool,
    output_host: Option<HostId>,
    send_enabled: bool,
    peers: HashMap<HostId, (String, PeerHandle)>,
    state: AudioState,
    error: Option<String>,
    latency_ms: Option<f64>,
    sources: Vec<AudioSourceSnapshot>,
    stream_id_seq: u16,
    tx_worker: Option<TxWorker>,
    rx_worker: Option<RxWorker>,
    rx_cmd_tx: Option<flume::Sender<RxCmd>>,
}

/// Daemon-owned coordinator for Space-wide audio streaming.
pub struct AudioManager {
    log: DelayLog,
    local_id: HostId,
    backend: Arc<dyn AudioBackend>,
    events_tx: broadcast::Sender<EngineEvent>,
    // Device startup and shutdown may overlap peer, settings and transport events.
    workers: Mutex<()>,
    inner: Mutex<AudioInner>,
}

impl AudioManager {
    pub fn new(
        local_id: HostId,
        backend: Arc<dyn AudioBackend>,
        send_enabled: bool,
        events_tx: broadcast::Sender<EngineEvent>,
    ) -> Arc<Self> {
        Self::with_log(
            local_id,
            backend,
            send_enabled,
            events_tx,
            DelayLog::default(),
        )
    }

    pub(crate) fn with_diagnostics(
        local_id: HostId,
        backend: Arc<dyn AudioBackend>,
        send_enabled: bool,
        events_tx: broadcast::Sender<EngineEvent>,
        dir: std::path::PathBuf,
    ) -> Arc<Self> {
        Self::with_log(
            local_id,
            backend,
            send_enabled,
            events_tx,
            DelayLog::new(dir),
        )
    }

    fn with_log(
        local_id: HostId,
        backend: Arc<dyn AudioBackend>,
        send_enabled: bool,
        events_tx: broadcast::Sender<EngineEvent>,
        log: DelayLog,
    ) -> Arc<Self> {
        Arc::new(Self {
            log,
            local_id,
            backend,
            events_tx,
            workers: Mutex::new(()),
            inner: Mutex::new(AudioInner {
                in_space: false,
                output_host: None,
                send_enabled,
                peers: HashMap::new(),
                state: AudioState::Off,
                error: None,
                latency_ms: None,
                sources: Vec::new(),
                stream_id_seq: 1,
                tx_worker: None,
                rx_worker: None,
                rx_cmd_tx: None,
            }),
        })
    }

    /// Current camelCase-serializable [`AudioSnapshot`] for UI / CLI.
    pub fn snapshot(&self) -> AudioSnapshot {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        AudioSnapshot {
            output_host: g.output_host,
            send_enabled: g.send_enabled,
            local_mute_unsupported: g.tx_worker.as_ref().is_some_and(|w| w.capture.local_mute_unsupported()),
            state: g.state,
            latency_ms: g.latency_ms,
            sources: g.sources.clone(),
            error: g.error.clone(),
        }
    }

    /// Attach to a newly started Space [`NetNode`] and reconcile capture/playback roles.
    pub fn on_space_started(self: &Arc<Self>, net: &Arc<NetNode>, output_host: Option<HostId>) {
        let mgr = Arc::downgrade(self);
        net.set_datagram_handler(Some(Arc::new(move |from, lane, payload| {
            if lane != DatagramLane::Audio {
                return;
            }
            let Some(pkt) = AudioPacket::decode(&payload) else {
                return;
            };
            if let Some(m) = mgr.upgrade() {
                m.on_audio_packet(from, pkt);
            }
        })));

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.in_space = true;
            g.output_host = output_host;
            g.peers.clear();
        }
        self.reconcile();
    }

    /// Detach from the Space and stop all capture/playback workers.
    pub fn on_space_stopped(&self) {
        let _workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let (tx_w, rx_w) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.in_space = false;
            g.output_host = None;
            g.peers.clear();
            g.state = AudioState::Off;
            g.error = None;
            g.latency_ms = None;
            g.sources.clear();
            g.rx_cmd_tx = None;
            (g.tx_worker.take(), g.rx_worker.take())
        };
        if let Some(w) = tx_w {
            w.stop();
        }
        if let Some(w) = rx_w {
            w.stop();
        }
    }

    /// Register an online peer and reconcile audio streaming state.
    pub fn on_peer_connected(self: &Arc<Self>, host_id: HostId, name: String, sender: PeerHandle) {
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.peers.insert(host_id, (name, sender));
        }
        self.reconcile();
    }

    /// Remove a disconnected peer and reconcile audio streaming state.
    pub fn on_peer_disconnected(self: &Arc<Self>, host_id: HostId) {
        let rx_tx = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.peers.remove(&host_id);
            g.rx_cmd_tx.clone()
        };
        if let Some(tx) = rx_tx {
            let _ = tx.try_send(RxCmd::RemoveSource(host_id));
        }
        self.reconcile();
    }

    /// Publish the winning Space setting under the engine's state lock. Reconcile after unlocking.
    pub(crate) fn set_output_host(&self, output_host: Option<HostId>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.output_host = output_host;
    }

    /// Publish the local send toggle alongside the corresponding persisted setting.
    pub(crate) fn set_send_enabled(&self, enabled: bool) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.send_enabled = enabled;
    }

    /// Trigger OS audio capture permission request (macOS System Audio Recording) and retry.
    pub fn request_permission(self: &Arc<Self>) {
        self.backend.request_permission();
        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.state == AudioState::PermissionNeeded {
                g.error = None;
            }
        }
        self.reconcile();
    }

    /// Shut down all audio threads cleanly (called from `Engine::shutdown`).
    pub fn shutdown(&self) {
        self.on_space_stopped();
    }

    /// Non-blocking ingress from `seam-udp-rx` (or `NetEvent::Datagram` fallback) for
    /// `DatagramLane::Audio` packets.
    pub(crate) fn on_datagram(&self, from: HostId, lane: DatagramLane, payload: &[u8]) {
        if lane != DatagramLane::Audio {
            return;
        }
        let Some(pkt) = AudioPacket::decode(payload) else {
            return;
        };
        self.on_audio_packet(from, pkt);
    }

    fn on_audio_packet(&self, from: HostId, pkt: AudioPacket) {
        let arrived = Instant::now();
        let rx_tx = {
            let Ok(mut g) = self.inner.try_lock() else {
                return;
            };
            if pkt.flags == FLAG_TIMING_REPORT && g.state == AudioState::Streaming {
                let Some(tx) = &mut g.tx_worker else { return };
                if from == tx.sink_id
                    && pkt.stream_id == tx.stream_id
                    && tx
                        .last_report
                        .is_none_or(|(seq, _)| (pkt.seq.wrapping_sub(seq) as i32) > 0)
                {
                    tx.last_report = Some((pkt.seq, arrived));
                    const MAX_TIMING_REPORT_US: u32 = 10_000_000;
                    let estimate =
                        Some(f64::from(pkt.timestamp_ms.min(MAX_TIMING_REPORT_US)) / 1000.0);
                    if g.latency_ms != estimate {
                        g.latency_ms = estimate;
                        let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
                    }
                }
                return;
            }
            g.rx_cmd_tx.clone()
        };
        if let Some(tx) = rx_tx {
            // Bounded non-blocking enqueue: drop if audio decode thread is saturated, never stall UDP RX.
            let _ = tx.try_send(RxCmd::Packet { from, pkt, arrived });
        }
    }

    /// Reconcile active TX/RX worker threads with `(in_space, output_host, send_enabled, peers)`.
    pub fn reconcile(self: &Arc<Self>) {
        let _workers = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        let mut to_stop_tx: Option<TxWorker> = None;
        let mut to_stop_rx: Option<RxWorker> = None;
        let mut start_rx = false;
        let mut start_tx: Option<(HostId, PeerHandle, u16)> = None;
        let mut changed = false;

        {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let prev_state = g.state;

            if !g.in_space || g.output_host.is_none() {
                to_stop_tx = g.tx_worker.take();
                to_stop_rx = g.rx_worker.take();
                g.rx_cmd_tx = None;
                g.state = AudioState::Off;
                g.error = None;
                g.latency_ms = None;
                g.sources.clear();
            } else if g.output_host == Some(self.local_id) {
                // Role: Audio Sink (receive + mix + play).
                to_stop_tx = g.tx_worker.take();
                if g.rx_worker.is_none() {
                    start_rx = true;
                } else {
                    g.state = if g.sources.iter().any(|s| s.active) {
                        AudioState::Receiving
                    } else {
                        AudioState::Waiting
                    };
                }
            } else {
                // Role: Audio Source (capture + encode + send UDP to sink).
                let sink_id = g.output_host.unwrap();
                to_stop_rx = g.rx_worker.take();
                g.rx_cmd_tx = None;
                g.sources.clear();

                if !g.send_enabled {
                    to_stop_tx = g.tx_worker.take();
                    g.state = AudioState::Off;
                    g.error = None;
                    g.latency_ms = None;
                } else if let Some((_, sink_handle)) = g.peers.get(&sink_id).cloned() {
                    if !sink_handle.is_audio_available() || !sink_handle.is_udp_active() {
                        to_stop_tx = g.tx_worker.take();
                        g.state =
                            if !sink_handle.is_audio_available() || sink_handle.is_udp_fallback() {
                                AudioState::NeedsUdp
                            } else {
                                AudioState::Waiting
                            };
                        g.error = None;
                        g.latency_ms = None;
                    } else {
                        let already_running = g.tx_worker.as_ref().is_some_and(|w| {
                            w.sink_id == sink_id && w.sink_conn_id == sink_handle.conn_id()
                        });
                        if !already_running {
                            to_stop_tx = g.tx_worker.take();
                            g.stream_id_seq = g.stream_id_seq.wrapping_add(1).max(1);
                            start_tx = Some((sink_id, sink_handle, g.stream_id_seq));
                        } else {
                            g.state = AudioState::Streaming;
                        }
                    }
                } else {
                    // Sink is currently offline.
                    to_stop_tx = g.tx_worker.take();
                    g.state = AudioState::Waiting;
                    g.error = None;
                    g.latency_ms = None;
                }
            }

            if g.state != prev_state {
                changed = true;
            }
        }

        // Stop old workers outside the lock so joins never deadlock with callbacks.
        if let Some(w) = to_stop_tx {
            w.stop();
        }
        if let Some(w) = to_stop_rx {
            w.stop();
        }

        if start_rx {
            match self.spawn_rx_worker() {
                Ok(worker) => {
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.in_space && g.output_host == Some(self.local_id) {
                        g.rx_cmd_tx = Some(worker.cmd_tx.clone());
                        g.rx_worker = Some(worker);
                        g.state = AudioState::Waiting;
                        g.error = None;
                        changed = true;
                    } else {
                        drop(g);
                        worker.stop();
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start audio playback");
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.state = AudioState::Error;
                    g.error = Some(err.to_string());
                    changed = true;
                }
            }
        }

        if let Some((sink_id, sink_handle, stream_id)) = start_tx {
            match self.spawn_tx_worker(sink_id, sink_handle, stream_id) {
                Ok(worker) => {
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if g.in_space && g.output_host == Some(sink_id) && g.send_enabled {
                        g.tx_worker = Some(worker);
                        g.state = AudioState::Streaming;
                        g.latency_ms = None;
                        g.error = None;
                        changed = true;
                    } else {
                        drop(g);
                        worker.stop();
                    }
                }
                Err(AudioError::PermissionNeeded) => {
                    tracing::warn!("system audio capture requires OS permission");
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.state = AudioState::PermissionNeeded;
                    g.error = None;
                    changed = true;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "failed to start system audio capture");
                    let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.state = AudioState::Error;
                    g.error = Some(err.to_string());
                    changed = true;
                }
            }
        }

        if changed {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
    }

    fn spawn_tx_worker(
        self: &Arc<Self>,
        sink_id: HostId,
        sink_handle: PeerHandle,
        stream_id: u16,
    ) -> Result<TxWorker, AudioError> {
        let mut encoder = AudioEncoder::new(DEFAULT_BITRATE_BPS)?;
        let lookahead_ms = encoder.lookahead_ms();
        let (pcm_tx, pcm_rx) = flume::bounded(seam_audio::capture::QUEUE_FRAMES);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop);

        let log = self.log.sender();
        let started = Instant::now();
        let mut frames = seam_audio::capture::CaptureFrames::default();
        let capture = self.backend.start_timed_capture(
            true,
            Box::new(move |pcm, start| {
                if !stop_cb.load(Ordering::Acquire) {
                    frames.push_timed(pcm, start, Instant::now(), |frame, timing| {
                        pcm_tx.try_send((frame.copied(), timing)).is_ok()
                    });
                }
            }),
        )?;

        let stop_t = Arc::clone(&stop);
        let sink_conn_id = sink_handle.conn_id();
        let thread = std::thread::Builder::new()
            .name("seam-audio-tx".into())
            .spawn(move || {
                seam_audio::scheduling::prioritize_audio_thread();
                let mut backlog = seam_audio::capture::CaptureBacklog::default();
                let mut silence = SilenceDetector::default();
                let mut opus_buf = [0u8; MAX_OPUS_PACKET_BYTES];
                let mut wire_buf = [0u8; AUDIO_HEADER_LEN + MAX_OPUS_PACKET_BYTES];
                let mut seq: u32 = 0;
                let mut last_log = started;
                let mut sample = Sample {
                    tx: true,
                    ..Sample::default()
                };
                let mut last_report = None;
                let mut pkt = AudioPacket {
                    stream_id,
                    seq: 0,
                    timestamp_ms: 0,
                    flags: 0,
                    payload: Vec::with_capacity(MAX_OPUS_PACKET_BYTES),
                };

                while !stop_t.load(Ordering::Acquire) {
                    let first = match pcm_rx.recv_timeout(Duration::from_millis(50)) {
                        Ok(c) => c,
                        Err(flume::RecvTimeoutError::Timeout) => continue,
                        Err(flume::RecvTimeoutError::Disconnected) => break,
                    };

                    if sink_handle.is_udp_fallback() {
                        continue;
                    }

                    let encode_start = Instant::now();
                    sample.capture = sample.capture.max(
                        encode_start
                            .saturating_duration_since(first.1.first_sample)
                            .as_micros() as u64,
                    );
                    if last_log.elapsed() >= Duration::from_secs(1) {
                        if let Some(log) = &log {
                            let _ = log.try_send(sample);
                        }
                        sample = Sample {
                            tx: true,
                            ..Sample::default()
                        };
                        last_log = Instant::now();
                    }
                    let Some((frame, timing)) = backlog.select_timed(first, encode_start, || {
                        let next = pcm_rx.try_recv().ok()?;
                        sample.stale += 1;
                        Some(next)
                    }) else {
                        sample.stale += 1;
                        continue;
                    };
                    while let Some(wait) = timing.encode_at.checked_duration_since(Instant::now()) {
                        if stop_t.load(Ordering::Acquire) {
                            break;
                        }
                        std::thread::park_timeout(wait);
                    }
                    if stop_t.load(Ordering::Acquire) {
                        break;
                    }
                    let deadline = timing.deadline();
                    let encode_start = Instant::now();
                    if encode_start >= deadline {
                        sample.stale += 1;
                        continue;
                    }
                    pkt.seq = seq;
                    let frame_start = timing.first_sample;
                    pkt.timestamp_ms =
                        frame_start.saturating_duration_since(started).as_millis() as u32;
                    pkt.payload.clear();
                    let decision = match &frame {
                        Some(pcm) => silence.process(pcm),
                        None => silence.end_idle(),
                    };
                    match decision {
                        SilenceDecision::Suppress => {
                            continue;
                        }
                        SilenceDecision::SendSilenceEnd => {
                            pkt.flags = FLAG_SILENCE_END;
                        }
                        SilenceDecision::SendAudio => {
                            let Ok(n) =
                                encoder.encode_frame(frame.as_ref().unwrap(), &mut opus_buf)
                            else {
                                continue;
                            };
                            pkt.flags = FLAG_FEC_ENABLED;
                            pkt.payload.extend_from_slice(&opus_buf[..n]);
                        }
                    }
                    sample.encode = sample.encode.max(encode_start.elapsed().as_micros() as u64);
                    if Instant::now() >= deadline {
                        sample.stale += 1;
                        continue;
                    }
                    let capture_ms = frame_start.elapsed().as_secs_f64() * 1000.0 + lookahead_ms;
                    if let Some(len) = pkt.encode_into(&mut wire_buf) {
                        let _ = sink_handle.send_audio_before(&wire_buf[..len], deadline);
                    }
                    if !pkt.is_silence_end()
                        && last_report
                            .is_none_or(|at: Instant| at.elapsed() >= Duration::from_millis(250))
                    {
                        let report = AudioPacket::timing_report(stream_id, seq, capture_ms);
                        let _ = sink_handle.send_datagram(DatagramLane::Audio, &report);
                        last_report = Some(Instant::now());
                    }
                    seq = seq.wrapping_add(1);
                }
            })
            .map_err(|e| AudioError::Backend(format!("failed to spawn seam-audio-tx: {e}")))?;

        Ok(TxWorker {
            stream_id,
            last_report: None,
            sink_id,
            sink_conn_id,
            stop,
            capture,
            reported_mute_unsupported: false,
            thread: Some(thread),
        })
    }

    /// Release capture on fallback and reopen it when the peer's UDP path recovers.
    pub(crate) fn check_transport(self: &Arc<Self>) {
        let changed = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(worker) = &mut g.tx_worker {
                let unsupported = worker.capture.local_mute_unsupported();
                if unsupported != worker.reported_mute_unsupported {
                    worker.reported_mute_unsupported = unsupported;
                    let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
                }
            }
            if g.state == AudioState::Streaming
                && g.latency_ms.is_some()
                && g.tx_worker
                    .as_ref()
                    .and_then(|w| w.last_report)
                    .is_some_and(|(_, at)| at.elapsed() > Duration::from_millis(1500))
            {
                g.latency_ms = None;
                let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
            }
            g.in_space
                && g.send_enabled
                && g.output_host
                    .and_then(|id| g.peers.get(&id))
                    .is_some_and(|(_, peer)| {
                        if !peer.is_audio_available() {
                            g.state != AudioState::NeedsUdp
                        } else if peer.is_udp_active() {
                            matches!(g.state, AudioState::NeedsUdp | AudioState::Waiting)
                        } else {
                            g.tx_worker.is_some()
                                || peer.is_udp_fallback() != (g.state == AudioState::NeedsUdp)
                        }
                    })
        };
        if changed {
            self.reconcile();
        }
    }

    fn spawn_rx_worker(self: &Arc<Self>) -> Result<RxWorker, AudioError> {
        let mut playback = self.backend.start_playback()?;
        let (cmd_tx, cmd_rx) = flume::bounded::<RxCmd>(256);
        let (report_tx, reports) = flume::bounded(2);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_t = Arc::clone(&stop);
        // Snapshot locks, peer names and feedback datagrams are outside the mix deadline.
        let mgr = Arc::downgrade(self);
        let log = self.log.sender();
        let reporter = std::thread::Builder::new()
            .name("seam-audio-status".into())
            .spawn(move || {
                let mut last_log = Instant::now();
                while let Ok(report) = reports.recv() {
                    let Some(m) = mgr.upgrade() else { break };
                    let sample = m.update_rx_stats(report);
                    if last_log.elapsed() >= Duration::from_secs(1) {
                        if let (Some(tx), Some(sample)) = (&log, sample) {
                            let _ = tx.try_send(sample);
                        }
                        last_log = Instant::now();
                    }
                }
            })
            .map_err(|e| AudioError::Backend(format!("failed to spawn seam-audio-status: {e}")))?;

        let thread = std::thread::Builder::new()
            .name("seam-audio-rx".into())
            .spawn(move || {
                seam_audio::scheduling::prioritize_audio_thread();
                let mut mixer = AudioMixer::new();
                let mut mix_buf = [0.0f32; FRAME_FLOATS];
                let tick = Duration::from_millis(FRAME_MS as u64);
                let mut next_tick = Instant::now() + tick;
                let mut last_report = Instant::now();
                let mut prev_active = false;

                while !stop_t.load(Ordering::Acquire) {
                    // Only advance complete blocks, including any fractional clock correction.
                    // A missing packet keeps its normal FEC deadline.
                    let mut pending = cmd_rx.capacity().unwrap_or_default();
                    while !stop_t.load(Ordering::Acquire) {
                        let deadline = if mixer.ready_to_mix() {
                            next_tick - tick * mixer.early_ticks()
                        } else {
                            next_tick
                        };
                        let cmd = if Instant::now() < deadline {
                            cmd_rx.recv_deadline(deadline).ok()
                        } else if pending > 0 {
                            // Include packets received during a late mix before deciding
                            // whether to conceal. Bound the drain under sustained traffic.
                            pending -= 1;
                            cmd_rx.try_recv().ok()
                        } else {
                            break;
                        };
                        match cmd {
                            Some(RxCmd::Packet { from, pkt, arrived }) => {
                                mixer.push_packet(from, pkt, arrived);
                            }
                            Some(RxCmd::RemoveSource(id)) => mixer.remove_source(id),
                            Some(RxCmd::Stop) => {
                                stop_t.store(true, Ordering::Release);
                                break;
                            }
                            None => break,
                        }
                    }
                    if stop_t.load(Ordering::Acquire) {
                        break;
                    }

                    let now = Instant::now();
                    let (buffered, request) = playback.buffer_status();
                    let recover = mixer.limit_output_buffer(buffered, request, now);
                    let is_active = mixer.mix_into(&mut mix_buf, now) > 0;
                    if is_active {
                        let _ = playback.write_before(
                            &mix_buf,
                            mixer.playback_lookahead(),
                            recover,
                            now.min(next_tick),
                            mixer.deadline().unwrap_or(now + tick),
                        );
                    }

                    if is_active != prev_active
                        || last_report.elapsed() >= Duration::from_millis(250)
                    {
                        prev_active = is_active;
                        last_report = now;
                        let mix_us = now.elapsed().as_micros() as u64;
                        let mut per_source = mixer.source_stats(now);
                        per_source.retain(|(_, st)| st.active);
                        let _ = report_tx.try_send(PlayoutStats {
                            per_source,
                            mix_us,
                            playback_ms: playback.latency_ms(),
                            fifo_ms: playback.fifo_latency_ms(),
                            expired_pairs: playback.expired_pairs(),
                            request_pairs: request,
                        });
                    }

                    next_tick += tick;
                    let after = Instant::now();
                    if after > next_tick + Duration::from_millis(50) {
                        // Catch up smoothly if the OS paused the thread (e.g. sleep/wake).
                        next_tick = after + tick;
                    }
                }
                playback.stop();
            })
            .map_err(|e| AudioError::Backend(format!("failed to spawn seam-audio-rx: {e}")))?;

        Ok(RxWorker {
            cmd_tx,
            reporter,
            stop,
            thread: Some(thread),
        })
    }

    fn update_rx_stats(&self, report: PlayoutStats) -> Option<Sample> {
        let mut sample = None;
        let mut feedback = Vec::new();
        let changed = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.output_host != Some(self.local_id) {
                return None;
            }
            let prev_state = g.state;

            let mut next_sources = Vec::with_capacity(report.per_source.len());
            let mut max_latency: Option<f64> = None;
            for (host_id, st) in report.per_source {
                let (name, net_half_rtt) = g
                    .peers
                    .get(&host_id)
                    .map(|(n, h)| (n.clone(), h.latency_ms().unwrap_or(0.0) * 0.5))
                    .unwrap_or_else(|| ("Peer".to_string(), 0.0));
                let total_lat = ((st.capture_ms
                    + net_half_rtt
                    + st.residence_ms
                    + report.playback_ms
                    + report.mix_us as f64 / 1000.0)
                    * 10.0)
                    .round()
                    / 10.0;
                if st.active {
                    if max_latency.is_none_or(|prior| total_lat >= prior) {
                        sample = Some(Sample {
                            capture: (1000.0 * st.capture_ms) as u64,
                            half_rtt: (1000.0 * net_half_rtt) as u64,
                            excess: (1000.0 * st.transit_excess_ms) as u64,
                            queue: (1000.0 * st.residence_ms) as u64,
                            mix: report.mix_us,
                            device: (1000.0 * (report.playback_ms - report.fifo_ms)) as u64,
                            fifo: (1000.0 * report.fifo_ms) as u64,
                            stale: st.expired_blocks,
                            expired_pairs: report.expired_pairs,
                            gap_frames: st.gap_frames,
                            request_pairs: report.request_pairs as u64,
                            reserve_ms: st.reserve_ms as u64,
                            ..Sample::default()
                        });
                        max_latency = Some(total_lat);
                    }
                    if let Some((_, peer)) = g.peers.get(&host_id) {
                        feedback.push((
                            peer.clone(),
                            AudioPacket::timing_report(
                                st.stream_id,
                                st.decoded_frames as u32,
                                total_lat,
                            ),
                        ));
                    }
                }
                next_sources.push(AudioSourceSnapshot {
                    host_id,
                    name,
                    active: st.active,
                    latency_ms: total_lat,
                    jitter_ms: st.jitter_ms,
                    loss_percent: st.loss_percent,
                });
            }
            next_sources.sort_by_cached_key(|s| (s.name.to_lowercase(), s.host_id));

            let any_active = next_sources.iter().any(|s| s.active);
            g.state = if any_active {
                AudioState::Receiving
            } else {
                AudioState::Waiting
            };
            g.latency_ms = max_latency;
            let changed = g.state != prev_state || g.sources != next_sources;
            g.sources = next_sources;
            changed
        };

        for (peer, wire) in feedback {
            let _ = peer.send_datagram(DatagramLane::Audio, &wire);
        }
        if changed {
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
        sample
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{Duration, Instant};

    use seam_audio::{FRAME_FLOATS, FRAME_SAMPLES};
    use seam_net::{UdpFaultConfig, DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL};
    use seam_proto::{DisplayInfo, Os};
    use uuid::Uuid;

    use crate::audio::AudioState;
    use crate::mock::MockPlatform;
    use crate::{Engine, EngineStartOptions};

    fn display(id: u32) -> DisplayInfo {
        DisplayInfo {
            id,
            name: format!("Display {id}"),
            local_x: 0,
            local_y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            primary: true,
        }
    }

    fn loopback_opts(id: Uuid, name: &str) -> EngineStartOptions {
        EngineStartOptions {
            // These add several computers in a row; joining that closes by itself has its own tests.
            auto_close_joins: false,
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            enable_mdns: false,
            ping_interval: Duration::from_millis(80),
            peer_timeout: Duration::from_millis(1000),
            udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
            udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
            udp_fault: UdpFaultConfig::default(),
            ip_backoff: seam_net::IpBackoffConfig::default(),
            host_id: Some(id),
            host_name: Some(name.to_string()),
            ..EngineStartOptions::default()
        }
    }

    fn wait_until<F>(timeout: Duration, mut cond: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = Instant::now() + timeout;
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    fn two_engines_audio_streaming_settings_propagation_permission_and_toggle() {
        let dir_a = std::env::temp_dir().join(format!("seam-audio-a-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("seam-audio-b-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let id_a = Uuid::from_u128(901);
        let id_b = Uuid::from_u128(902);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2)]);

        let engine_a =
            Engine::start_with_backend(dir_a.clone(), backend_a, loopback_opts(id_a, "WinPC"))
                .unwrap();
        let engine_b =
            Engine::start_with_backend(dir_b.clone(), backend_b, loopback_opts(id_b, "MacBook"))
                .unwrap();

        let code = engine_a.create_space("AudioSpace", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a
                .snapshot()
                .peers
                .iter()
                .any(|p| p.id == id_b && p.online)
                && engine_b
                    .snapshot()
                    .peers
                    .iter()
                    .any(|p| p.id == id_a && p.online)
        }));

        // Initially audio is Off on both hosts, sendEnabled defaults to true.
        assert_eq!(engine_a.snapshot().audio.state, AudioState::Off);
        assert_eq!(engine_b.snapshot().audio.state, AudioState::Off);
        assert!(engine_a.snapshot().audio.send_enabled);
        assert!(engine_b.snapshot().audio.send_enabled);

        // Non-owner member B sets outputHost = A (any member can set it; propagates via SpaceOptions!).
        engine_b.set_audio_output_host(Some(id_a)).unwrap();

        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().audio.output_host == Some(id_a)
                && engine_b.snapshot().audio.output_host == Some(id_a)
                && engine_b.snapshot().audio.state == AudioState::Streaming
                && mock_b.audio().is_capture_running()
                && mock_a.audio().is_playback_running()
        }));

        // Push 12 frames (120 ms) of 440 Hz stereo sine wave into B's mock capture!
        for f in 0..12 {
            let mut pcm = [0.0f32; FRAME_FLOATS];
            for i in 0..FRAME_SAMPLES {
                let t = (f * FRAME_SAMPLES + i) as f32 / 48_000.0;
                let s = (TAU * 440.0 * t).sin() * 0.45;
                pcm[i * 2] = s;
                pcm[i * 2 + 1] = s;
            }
            assert!(mock_b.audio().push_capture_pcm(&pcm));
            std::thread::sleep(Duration::from_millis(10));
        }

        // Sink A must decode, mix, and play non-silent audio frames onto MockAudioPlayback!
        assert!(
            mock_a
                .audio()
                .wait_for_played(Duration::from_secs(3), |frames| {
                    frames
                        .iter()
                        .any(|fr| fr.iter().fold(0.0f32, |m, &s| m.max(s.abs())) > 0.1)
                }),
            "expected sink A to play decoded audio streamed from B"
        );

        assert!(wait_until(Duration::from_secs(2), || {
            let snap = engine_a.snapshot().audio;
            snap.state == AudioState::Receiving
                && snap.sources.iter().any(|s| s.host_id == id_b && s.active)
                && snap.latency_ms.is_some()
        }));

        // Verify camelCase JSON contract for UI.
        let json = serde_json::to_value(engine_a.snapshot()).unwrap();
        assert_eq!(
            json["audio"]["outputHost"],
            serde_json::json!(id_a.to_string())
        );
        assert_eq!(json["audio"]["sendEnabled"], serde_json::json!(true));
        assert_eq!(json["audio"]["state"], serde_json::json!("receiving"));
        assert!(json["audio"]["sources"].as_array().unwrap().len() == 1);

        // Toggle sendEnabled = false on B -> B stops capturing and enters Off state.
        engine_b.set_audio_send(false);
        assert!(wait_until(Duration::from_secs(2), || {
            engine_b.snapshot().audio.state == AudioState::Off
                && !mock_b.audio().is_capture_running()
        }));
        assert!(wait_until(Duration::from_secs(3), || {
            crate::config::Config::load_or_create(&dir_b, None, None).is_ok_and(|saved| {
                !saved.options.audio_send_enabled
                    && saved.space_options.and_then(|opts| opts.audio_output_host) == Some(id_a)
            })
        }));

        // Simulate macOS permission denial on B, then re-enable sendEnabled -> PermissionNeeded!
        mock_b.audio().set_permission_denied(true);
        engine_b.set_audio_send(true);
        assert!(wait_until(Duration::from_secs(2), || {
            engine_b.snapshot().audio.state == AudioState::PermissionNeeded
        }));

        // Grant permission and call request_audio_permission() -> recovers to Streaming!
        mock_b.audio().set_permission_denied(false);
        engine_b.request_audio_permission();
        assert_eq!(mock_b.audio().permission_request_count(), 1);
        assert!(wait_until(Duration::from_secs(2), || {
            engine_b.snapshot().audio.state == AudioState::Streaming
                && mock_b.audio().is_capture_running()
        }));

        // Turn audio Off from A -> propagates to B, both stop capture/playback.
        engine_a.set_audio_output_host(None).unwrap();
        assert!(wait_until(Duration::from_secs(2), || {
            engine_a.snapshot().audio.state == AudioState::Off
                && engine_b.snapshot().audio.state == AudioState::Off
                && !mock_b.audio().is_capture_running()
                && !mock_a.audio().is_playback_running()
        }));

        // A selected offline member stays selectable. Removing that member turns audio off.
        engine_b.shutdown();
        engine_a.set_audio_output_host(Some(id_b)).unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().audio.state == AudioState::Waiting && !mock_a.audio().is_capture_running()
        }));
        engine_a.remove_member(id_b).unwrap();
        assert_eq!(engine_a.snapshot().audio.output_host, None);
        assert_eq!(engine_a.snapshot().audio.state, AudioState::Off);
        assert!(engine_a.set_audio_output_host(Some(id_b)).is_err());
        engine_a.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn source_displays_the_sinks_playout_estimate_over_the_audio_lane() {
        let root = std::env::temp_dir().join(format!("seam-audio-feedback-{}", Uuid::new_v4()));
        let start = |name: &str| {
            let id = Uuid::new_v4();
            let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![display(1)]);
            let engine =
                Engine::start_with_backend(root.join(name), backend, loopback_opts(id, name))
                    .unwrap();
            (id, mock, engine)
        };
        let (sink_id, _, sink) = start("Sink");
        let (_, mock, source) = start("Source");
        let code = sink.create_space("Audio feedback", None).unwrap();
        source
            .join_space_at(&code, None, &[sink.listen_addr().unwrap()])
            .unwrap();
        sink.set_audio_output_host(Some(sink_id)).unwrap();
        assert!(wait_until(Duration::from_secs(5), || mock
            .audio()
            .is_capture_running()));
        let mut pcm = [0.0; FRAME_FLOATS];
        for (i, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            pair.fill((TAU * i as f32 / 120.0).sin() * 0.2);
        }
        assert!(wait_until(Duration::from_secs(4), || {
            mock.audio().push_capture_pcm(&pcm);
            let reported = source.snapshot().audio.latency_ms;
            reported.is_some_and(|ms| ms >= 16.0 && sink.snapshot().audio.latency_ms == Some(ms))
        }));
        source.shutdown();
        sink.shutdown();
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn audio_reports_needs_udp_when_udp_is_blocked() {
        let dir_a = std::env::temp_dir().join(format!("seam-audio-udp-a-{}", Uuid::new_v4()));
        let dir_b = std::env::temp_dir().join(format!("seam-audio-udp-b-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();

        let id_a = Uuid::from_u128(911);
        let id_b = Uuid::from_u128(912);

        let (_mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2)]);

        let mut opts_a = loopback_opts(id_a, "SinkA");
        opts_a.udp_fallback_timeout = Duration::from_millis(200);
        opts_a.udp_fault.block_udp = true;

        let mut opts_b = loopback_opts(id_b, "SrcB");
        opts_b.udp_fallback_timeout = Duration::from_millis(200);
        opts_b.udp_fault.block_udp = true;

        let engine_a = Engine::start_with_backend(dir_a.clone(), backend_a, opts_a).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), backend_b, opts_b).unwrap();

        let code = engine_a.create_space("UdpBlockedSpace", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_b
                .snapshot()
                .peers
                .iter()
                .any(|p| p.id == id_a && p.online)
        }));

        engine_a.set_audio_output_host(Some(id_a)).unwrap();

        // Once UDP fallback triggers, sender B reports `needsUdp`!
        assert!(
            wait_until(Duration::from_secs(3), || {
                engine_b.snapshot().audio.state == AudioState::NeedsUdp
                    && !mock_b.audio().is_capture_running()
            }),
            "expected needsUdp when UDP is blocked, got {:?}",
            engine_b.snapshot().audio
        );

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn timing_report_latency_is_clamped_to_sane_upper_bound() {
        use super::*;
        let local_id = Uuid::from_u128(921);
        let sink_id = Uuid::from_u128(922);
        let (tx_ev, _rx_ev) = broadcast::channel(16);
        let (_mock, plat) = MockPlatform::with_os(Os::Windows, vec![display(1)]);
        let backend: Arc<dyn seam_audio::AudioBackend> = plat.audio;
        let capture = backend.start_capture(false, Box::new(|_| {})).unwrap();
        let mgr = AudioManager::new(local_id, backend, true, tx_ev);

        {
            let mut g = mgr.inner.lock().unwrap();
            g.state = AudioState::Streaming;
            g.tx_worker = Some(TxWorker {
                stop: Arc::new(AtomicBool::new(false)),
                sink_id,
                sink_conn_id: 1,
                stream_id: 7,
                last_report: None,
                capture,
                reported_mute_unsupported: false,
                thread: None,
            });
        }

        // Spoofed u32::MAX timing report must be clamped to 10,000 ms (not ~4.29e6 ms).
        mgr.on_audio_packet(
            sink_id,
            AudioPacket {
                stream_id: 7,
                seq: 1,
                timestamp_ms: u32::MAX,
                flags: FLAG_TIMING_REPORT,
                payload: Vec::new(),
            },
        );
        assert_eq!(mgr.snapshot().latency_ms, Some(10_000.0));

        // Normal timing report (42.5 ms = 42_500 us) is preserved accurately.
        mgr.on_audio_packet(
            sink_id,
            AudioPacket {
                stream_id: 7,
                seq: 2,
                timestamp_ms: 42_500,
                flags: FLAG_TIMING_REPORT,
                payload: Vec::new(),
            },
        );
        assert_eq!(mgr.snapshot().latency_ms, Some(42.5));
    }
}
