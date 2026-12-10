//! Adaptive jitter buffer (20–80 ms, up to 130 ms while network stalls recur) with sequence reordering, stale-packet dropping,
//! Opus in-band FEC recovery, and packet-loss concealment (PLC).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::codec::AudioDecoder;
use crate::deadlines::Deadlines;
use crate::packet::AudioPacket;
use crate::{AudioError, CHANNELS, FRAME_FLOATS, FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE};

/// Minimum adaptive jitter buffer target depth (2 frames = 20 ms).
pub const MIN_JITTER_FRAMES: usize = 2;

/// Initial jitter buffer target depth (2 frames = 20 ms).
pub const INITIAL_JITTER_FRAMES: usize = 2;

/// Maximum adaptive jitter buffer target depth (8 frames = 80 ms).
pub const MAX_JITTER_FRAMES: usize = 8;

/// Hard cap on buffered frames above target before stale oldest frames are dropped (`10` = 100 ms).
pub const MAX_BUFFERED_FRAMES: usize = 10;

/// Re-arm prefill after six consecutive PLC frames (60 ms).
const MAX_CONSECUTIVE_PLC: u32 = 6;

/// Live statistics for a single remote audio source's jitter buffer.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SourceJitterStats {
    /// Current sender incarnation, used to scope playout feedback.
    pub stream_id: u16,
    /// Ingress to the first sample of a decoded packet in the mixed block, in ms.
    pub residence_ms: f64,
    /// Actual queued packet count at the latest start of playout.
    pub prefill_frames: usize,
    /// Source-measured capture, encoder backlog and Opus lookahead in milliseconds.
    pub capture_ms: f64,
    /// Media waiting to be mixed, including the decoded stereo tail.
    pub buffered_pairs: usize,
    /// Current target buffer latency in milliseconds (20–80 ms).
    pub buffer_latency_ms: f64,
    /// Smoothed RFC 3550-style inter-arrival jitter in milliseconds.
    pub jitter_ms: f64,
    /// Peak excess one-way transit above this stream's observed floor in the current second.
    pub transit_excess_ms: f64,
    /// Exponentially smoothed packet loss percentage (`0.0..=100.0`).
    pub loss_percent: f64,
    /// Total frames decoded normally.
    pub decoded_frames: u64,
    /// Total lost frames recovered via in-band FEC.
    pub fec_frames: u64,
    /// Total lost frames concealed via PLC.
    pub plc_frames: u64,
    /// Times the startup lookahead trim was returned to absorb a late packet.
    pub priming_recoveries: u64,
    /// Total stale/duplicate/overflow packets dropped.
    pub dropped_packets: u64,
    /// Decoded blocks past the capture-clock handoff deadline.
    pub expired_blocks: u64,
    /// Total 10 ms frames lost to concealment (PLC) or mid-stream drought/re-prefill silence.
    pub gap_frames: u64,
    /// Software depth the recurring-stall reserve is holding, in ms. Zero while it is off.
    pub reserve_ms: f64,
    /// Whether this source is actively delivering audio.
    pub active: bool,
}

/// Outcome of popping one 10 ms frame from [`JitterBuffer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PopOutcome {
    /// Decoded a real Opus packet.
    Decoded,
    /// Recovered a missing packet via in-band FEC from the subsequent packet.
    Fec,
    /// Concealed a missing packet via Opus PLC.
    Plc,
    /// Source is silent / prefilling — output buffer is zeroed.
    Silence,
}

/// Local projection of the sender's monotonic capture clock. The earliest
/// arrival is our reference, so constant one-way propagation is unobservable.
/// Allow up to 500 ppm relative clock drift; a queued burst cannot move the
/// reference forward at the speed of its queue growth.
#[derive(Default)]
struct MediaClock {
    reference: Option<(u32, Instant)>,
    sustained: crate::deadlines::SustainedExcess,
    silence_end: Option<u32>,
}

const PLAYOUT_BUDGET: Duration = Duration::from_millis(200);

impl MediaClock {
    fn observe(&mut self, stamp: u32, arrived: Instant) -> Instant {
        let Some((previous, local)) = self.reference else {
            self.reference = Some((stamp, arrived));
            return arrived;
        };
        let delta = stamp.wrapping_sub(previous) as i32;
        if delta < 0 {
            return local
                .checked_sub(Duration::from_millis(u64::from(delta.unsigned_abs())))
                .unwrap_or(local)
                .min(arrived);
        }
        let elapsed = Duration::from_millis(delta as u64);
        let projected = (local + elapsed + elapsed / 2000).min(arrived);
        let shift = self
            .sustained
            .observe(arrived - projected, arrived, Duration::from_millis(40));
        let projected = projected + shift;
        self.reference = Some((stamp, projected));
        projected
    }
}

/// Per-source adaptive jitter buffer coupled with an [`AudioDecoder`].
pub struct JitterBuffer {
    decoder: AudioDecoder,
    fresh_decoder: bool,
    stream_id: Option<u16>,
    /// Sequence number of the next frame to play out (`None` while waiting for first packet).
    next_seq: Option<u32>,
    /// True once initial prefill depth has been reached after start or a silence break.
    playing: bool,
    /// Adaptive target depth in 10 ms frames (`MIN_JITTER_FRAMES..=MAX_JITTER_FRAMES`).
    target_frames: usize,
    /// Buffered packets ordered by wrapping-relative sequence number.
    queue: BTreeMap<u32, (AudioPacket, Instant, Instant)>,
    media_clock: MediaClock,
    transit_window: Option<Instant>,
    pcm_deadlines: Deadlines,
    output_deadlines: Deadlines,
    decoded_deadline: Option<Instant>,
    last_good_deadline: Option<Instant>,
    pub(crate) block_deadline: Option<Instant>,
    /// Decoded stereo left over after matching the sender's sample clock to the mixer.
    pcm: Vec<f32>,
    trimmed_priming: bool,
    over_target_since: Option<Instant>,
    recovering: bool,
    /// First packet after a network pause that exceeded the gap on the source clock.
    burst_arrival: Option<Instant>,
    /// Most recent network stall / delay jump `(arrival_time, stalled_ms)`.
    last_stall: Option<(Instant, f64)>,
    /// Stalls seen in a row, each within 2 s of the one before.
    stall_run: u8,
    /// Active from the third stall of a run, preserving buffer headroom across bursts.
    /// Two stalls can be one radio scan; extra reserve would only add delay there.
    recurring_stall_until: Option<Instant>,
    /// Peak stall duration (ms) of the current run in the current and the previous 2 s
    /// window. The reserve covers the larger one, so it follows the stalls of the last
    /// 2-4 s down instead of keeping the peak of the whole episode.
    stall_peaks: [f64; 2],
    stall_window: Option<Instant>,
    /// Reserve target in frames at the previous mix.
    reserve_frames: usize,
    /// The reserve target shrank or ended: hand the excess back instead of leaving up to
    /// three frames above the normal target for the rest of the stream.
    return_reserve: bool,
    /// Last measured phase error before the empty-queue PLC timeout reset the clock.
    timeout_drift: f64,
    /// Signed phase error at the radio wake, in stereo pairs. A negative error is a fast sender.
    wake_drift: f64,
    /// Extra playout headroom in stereo pairs for the observed radio stall cadence.
    wake_guard: usize,
    restore_budget: usize,
    restore_pairs: usize,
    clock: PlayoutClock,
    consecutive_plc: u32,
    /// True after concealment or a mid-stream re-prefill until real audio or clean silence ends it.
    in_gap: bool,
    stable_frames: u32,
    regular_since: Option<Instant>,
    extra_startup: bool,
    restored_priming: bool,
    /// RFC 3550 inter-arrival jitter estimator (ms).
    jitter_ms: f64,
    last_arrival: Option<(Instant, u32)>,
    previous_seq: Option<u32>,
    capture_gap: Option<Instant>,
    loss_ewma: f64,
    last_packet_at: Option<Instant>,
    stats: SourceJitterStats,
}

impl JitterBuffer {
    pub fn new() -> Result<Self, AudioError> {
        Ok(Self {
            decoder: AudioDecoder::new()?,
            fresh_decoder: true,
            stream_id: None,
            next_seq: None,
            playing: false,
            target_frames: INITIAL_JITTER_FRAMES,
            queue: BTreeMap::new(),
            media_clock: MediaClock::default(),
            transit_window: None,
            pcm_deadlines: Deadlines::default(),
            output_deadlines: Deadlines::default(),
            decoded_deadline: None,
            last_good_deadline: None,
            block_deadline: None,
            pcm: Vec::with_capacity(FRAME_FLOATS * 2 + 8),
            trimmed_priming: false,
            over_target_since: None,
            recovering: false,
            burst_arrival: None,
            last_stall: None,
            stall_run: 0,
            recurring_stall_until: None,
            stall_peaks: [0.0; 2],
            stall_window: None,
            reserve_frames: 0,
            return_reserve: false,
            timeout_drift: 0.0,
            wake_drift: 0.0,
            wake_guard: FRAME_SAMPLES,
            restore_budget: 0,
            restore_pairs: 0,
            clock: PlayoutClock::default(),
            consecutive_plc: 0,
            in_gap: false,
            stable_frames: 0,
            regular_since: None,
            extra_startup: false,
            restored_priming: false,
            jitter_ms: 0.0,
            last_arrival: None,
            previous_seq: None,
            capture_gap: None,
            loss_ewma: 0.0,
            last_packet_at: None,
            stats: SourceJitterStats {
                buffer_latency_ms: (INITIAL_JITTER_FRAMES * FRAME_MS) as f64,
                ..SourceJitterStats::default()
            },
        })
    }

    /// Push a newly arrived [`AudioPacket`] into the jitter buffer.
    pub fn push(&mut self, pkt: AudioPacket, now: Instant) {
        if pkt.flags == crate::packet::FLAG_TIMING_REPORT {
            if self.stream_id == Some(pkt.stream_id) {
                self.stats.capture_ms = f64::from(pkt.timestamp_ms) / 1000.0;
            }
            return;
        }
        if self
            .last_packet_at
            .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_millis(250))
        {
            self.reset_clock();
        }
        // The signed wire timestamp is ambiguous only after half its wrap period.
        if self.last_packet_at.is_some_and(|at| {
            now.saturating_duration_since(at) > Duration::from_millis(i32::MAX as u64)
        }) {
            self.media_clock = MediaClock::default();
            self.last_good_deadline = None;
        }
        self.last_packet_at = Some(now);

        // Stream restart resets sequence tracking and decoder state cleanly.
        if self.stream_id != Some(pkt.stream_id) {
            if self
                .stream_id
                .is_some_and(|id| (pkt.stream_id.wrapping_sub(id) as i16) < 0)
            {
                self.stats.dropped_packets += 1;
                return;
            }
            self.stream_id = Some(pkt.stream_id);
            self.media_clock = MediaClock::default();
            self.last_good_deadline = None;
            self.stats.stream_id = pkt.stream_id;
            self.stats.residence_ms = 0.0;
            // Until the first timing report, assume one capture block and encoder lookahead.
            self.stats.capture_ms = FRAME_MS as f64 + 6.5;
            self.next_seq = None;
            self.playing = false;
            self.queue.clear();
            self.reset_clock();
            self.consecutive_plc = 0;
            self.in_gap = false;
            self.stable_frames = 0;
            self.last_arrival = None;
            self.capture_gap = None;
            self.previous_seq = None;
            self.target_frames = INITIAL_JITTER_FRAMES;
            self.jitter_ms = 0.0;
            self.loss_ewma = 0.0;
            self.decoder.reset();
            self.fresh_decoder = true;
        }

        // Update RFC 3550-style inter-arrival jitter estimate.
        if let Some((prev_at, prev_ts)) = self.last_arrival {
            let arrival_diff_ms = now.saturating_duration_since(prev_at).as_secs_f64() * 1000.0;
            let ts_diff_ms = f64::from(pkt.timestamp_ms.wrapping_sub(prev_ts) as i32);
            if self
                .previous_seq
                .is_some_and(|seq| pkt.seq.wrapping_sub(seq) == 1)
                && (18.0..100.0).contains(&ts_diff_ms)
            {
                self.capture_gap = Some(now);
            }
            // A radio wake releases old packets together, possibly out of order. A
            // sender that was silent for the same interval has no network backlog.
            let stall_gap = (50.0..250.0).contains(&arrival_diff_ms)
                && (-100.0..100.0).contains(&ts_diff_ms)
                && arrival_diff_ms - ts_diff_ms >= 40.0
                && !pkt.is_silence_end();
            if stall_gap {
                let stalled_ms = arrival_diff_ms.min(arrival_diff_ms - ts_diff_ms);
                let previous = self
                    .last_stall
                    .filter(|&(at, _)| now.saturating_duration_since(at) <= Duration::from_secs(2));
                // While the reserve of an episode is still held, the next stall continues
                // that episode. A radio that scans in rounds pauses for 2 to 3 s between
                // them; restarting the count there threw the reserve away at the first
                // stall of every round and rebuilt it two stalls later.
                if previous.is_some() || self.recurring_stall_active(now) {
                    self.stall_run = self.stall_run.saturating_add(1);
                } else {
                    self.stall_run = 1;
                    self.stall_peaks = [0.0; 2];
                    self.stall_window = None;
                }
                let window = *self.stall_window.get_or_insert(now);
                if now.saturating_duration_since(window) >= Duration::from_secs(2) {
                    self.stall_peaks = [0.0, self.stall_peaks[0]];
                    self.stall_window = Some(now);
                }
                if self.stall_run >= 2 {
                    self.stall_peaks[0] = self.stall_peaks[0].max(stalled_ms);
                }
                if self.stall_run >= 3 {
                    self.recurring_stall_until = Some(now + Duration::from_secs(3));
                }
                self.last_stall = Some((now, stalled_ms));
            }
            if stall_gap && arrival_diff_ms >= 60.0 {
                // The timeout may have just reset the estimator. Keep only its sign and
                // phase magnitude for this wake, never the previous stream's time anchor.
                self.wake_drift = if self.playing {
                    self.clock.drift
                } else {
                    self.timeout_drift
                };
                self.restore_pairs = 0;
                self.restore_budget = 0;
                if self.skewed_wake() {
                    // A shortening clock needs the next packet earlier. Restore at most
                    // 25 ms of its cut, or 7.5 ms for a lengthening clock.
                    let margin = FRAME_SAMPLES * 3 / 4;
                    self.restore_budget = if self.wake_drift < 0.0 {
                        FRAME_SAMPLES * 5 / 2
                    } else {
                        margin
                    };
                    if self.playing {
                        if let Some(next) = self.next_seq {
                            let late = seq_diff(next, pkt.seq);
                            if late > 0 && late <= self.consecutive_plc as i32 {
                                // Only rewind into the run replaced by explicit PLC.
                                let rewind = if self.wake_drift < 0.0 {
                                    late
                                } else {
                                    late.min(4)
                                } as u32;
                                self.next_seq = Some(next.wrapping_sub(rewind));
                                self.consecutive_plc -= rewind;
                            }
                        }
                    }
                }
                if let Some(previous) = self.burst_arrival {
                    let interval = now.saturating_duration_since(previous).as_secs_f64();
                    // One second of lost supply, plus 15% slack for variation between wakes.
                    // A reordered source timestamp cannot stall longer than the arrival gap.
                    let stalled_ms = arrival_diff_ms.min(arrival_diff_ms - ts_diff_ms);
                    let reserve = 1.15 * stalled_ms / interval * f64::from(SAMPLE_RATE) / 1000.0;
                    self.wake_guard =
                        (reserve as usize).clamp(FRAME_SAMPLES / 2, FRAME_SAMPLES * 2);
                }
                self.burst_arrival = Some(now);
                if !self.playing && !self.recurring_stall_active(now) {
                    self.target_frames = INITIAL_JITTER_FRAMES;
                }
            }
            if stall_gap && self.recurring_stall_active(now) && self.playing {
                if let Some(next) = self.next_seq {
                    let late = seq_diff(next, pkt.seq);
                    if late > 0 && late <= self.consecutive_plc as i32 {
                        let rewind = late as u32;
                        self.next_seq = Some(next.wrapping_sub(rewind));
                        self.consecutive_plc -= rewind;
                    }
                }
            }
            // Ignore huge gaps (e.g. resuming after digital silence > 250 ms).
            if ts_diff_ms > 0.0 && ts_diff_ms < 250.0 && arrival_diff_ms < 500.0 {
                let d = (arrival_diff_ms - ts_diff_ms).abs();
                if d > 3.0 {
                    self.regular_since = Some(now);
                }
                // Leave a further packet of headroom when arrivals are already uneven
                // during prefill. Regularly paced sources can start on the second packet.
                if !self.playing && d > 1.0 {
                    self.target_frames = self.target_frames.max(3);
                }
                self.jitter_ms += (d - self.jitter_ms) / 16.0;
            }
        }
        self.last_arrival = Some((now, pkt.timestamp_ms));
        self.previous_seq = Some(pkt.seq);
        self.regular_since.get_or_insert(now);

        // If we haven't started playing yet (or resumed from silence), anchor `next_seq`.
        if self.next_seq.is_none() {
            if pkt.is_silence_end() {
                // A truly idle capture endpoint may deliver its end marker after
                // the PLC timeout. Resume from the normal startup depth.
                self.target_frames = INITIAL_JITTER_FRAMES;
                self.media_clock.silence_end = Some(pkt.seq);
                self.last_arrival = None;
                self.consecutive_plc = 0;
                self.in_gap = false;
                self.reset_clock();
                return;
            }
            self.next_seq = Some(pkt.seq);
        }

        let next = self.next_seq.unwrap();
        let rel = seq_diff(pkt.seq, next);

        // Drop stale packets (already played or too far behind) and absurd future jumps.
        if !self.playing && rel < 0 && rel >= -(self.max_buffered_frames(now) as i32) {
            if self.fresh_decoder {
                // Start with the reordered pair and recover one packet of margin
                // through the playout clock instead of holding the first mix.
                self.clock.applied = -(FRAME_SAMPLES as f64);
            }
            self.next_seq = Some(pkt.seq);
        } else if rel < 0
            && self.recurring_stall_active(now)
            && self.last_stall.is_some_and(|(at, _)| {
                now.saturating_duration_since(at) < Duration::from_millis(500)
            })
            && -rel <= self.consecutive_plc as i32
        {
            // Out-of-order packet within the returning burst: reclaim its PLC slot.
            let rewind = (-rel) as u32;
            self.next_seq = Some(pkt.seq);
            self.consecutive_plc -= rewind;
        } else if rel < 0 {
            self.stats.dropped_packets += 1;
            // Late arrival indicates target buffer may be slightly too tight; bump up to max.
            self.bump_target_up();
            return;
        }
        if rel > 200 {
            // Large forward discontinuity (e.g. long silence or sender clock jump) -> resync.
            self.queue.clear();
            self.reset_clock();
            self.next_seq = Some(pkt.seq);
            self.playing = false;
            self.consecutive_plc = 0;
        }

        // Avoid duplicate insertion.
        if self.queue.contains_key(&pkt.seq) {
            self.stats.dropped_packets += 1;
            return;
        }
        if !pkt.is_silence_end() {
            self.clock.observe(pkt.seq, now);
            if self
                .media_clock
                .silence_end
                .is_some_and(|end| seq_diff(pkt.seq, end) > 0)
            {
                self.media_clock = MediaClock::default();
            }
        } else if self.queue.keys().all(|&seq| seq_diff(seq, pkt.seq) < 0) {
            self.media_clock.silence_end = Some(pkt.seq);
        }
        let earliest = self.media_clock.observe(pkt.timestamp_ms, now);
        if self
            .transit_window
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(1))
        {
            self.transit_window = Some(now);
            self.stats.transit_excess_ms = 0.0;
        }
        self.stats.transit_excess_ms = self
            .stats
            .transit_excess_ms
            .max(now.saturating_duration_since(earliest).as_secs_f64() * 1000.0);
        let deadline = earliest + PLAYOUT_BUDGET;
        self.queue.insert(pkt.seq, (pkt, now, deadline));

        // Enforce hard latency cap: drop oldest stale frames if queue grows beyond cap.
        let max_buffered = self.max_buffered_frames(now);
        while self.queue.len() > max_buffered {
            if let Some(oldest_seq) = self.first_queued() {
                self.queue.remove(&oldest_seq);
                self.stats.dropped_packets += 1;
                if let Some(cur_next) = self.next_seq {
                    if seq_diff(oldest_seq, cur_next) >= 0 {
                        self.next_seq = Some(oldest_seq.wrapping_add(1));
                    }
                }
            } else {
                break;
            }
        }

        // Adapt target depth based on observed jitter (clamped to 20–80 ms).
        let jitter_frames = ((self.jitter_ms * 2.0) / FRAME_MS as f64).ceil() as usize;
        let desired = jitter_frames.clamp(MIN_JITTER_FRAMES, MAX_JITTER_FRAMES);
        if desired > self.target_frames {
            self.target_frames = desired;
            // Outside a recurring-stall episode a higher target always re-arms prefill.
            if !self.recurring_stall_active(now) || self.queue.len() < desired {
                if self.playing {
                    self.in_gap = true;
                }
                self.playing = false;
            }
        }
        self.refresh_stats(now);
    }

    fn buffered_pairs(&self) -> usize {
        self.queue.len() * FRAME_SAMPLES + self.pcm.len() / CHANNELS
    }

    /// Time sustained excess on the whole source path. Each source owns its decoder
    /// queue, while the mixed FIFO and converter are shared by every source.
    pub(crate) fn limit_buffer(&mut self, playback_pairs: usize, now: Instant) -> bool {
        if self.recurring_stall_until.is_some_and(|until| now >= until) {
            self.recurring_stall_until = None;
        }
        let reserve_frames = self.recurring_target_frames(now);
        self.return_reserve |= reserve_frames < self.reserve_frames;
        self.reserve_frames = reserve_frames;
        let target_pairs = self.buffer_target_pairs(now);
        let total = self.buffered_pairs() + playback_pairs;
        if total <= target_pairs || !self.playing {
            self.recovering = false;
        }
        if self.return_reserve {
            // The playout clock may still be shortening packets after a transit step back
            // down. Leave it the depth it is going to remove on its own.
            // An overfull device FIFO is not this source's reserve: count at most the
            // share the reclaim below leaves at the device, and cut only the rest here.
            let own = self.buffered_pairs() + playback_pairs.min(crate::BUFFER_TARGET / 2);
            let excess = own.saturating_sub(target_pairs + self.clock.pending_cut());
            if excess == 0 || !self.playing {
                self.return_reserve = false;
            } else {
                self.trim_to(self.buffered_pairs().saturating_sub(excess), now);
            }
        }
        let total = self.buffered_pairs() + playback_pairs;
        if total > target_pairs + 3 * FRAME_SAMPLES && self.playing {
            let since = *self.over_target_since.get_or_insert(now);
            self.recovering |= now.saturating_duration_since(since) >= Duration::from_secs(1);
        } else {
            self.over_target_since = None;
        }
        if !self.recovering {
            if self.playing && self.after_network_stall(now) && total > target_pairs {
                // Decode a contiguous radio backlog. A fast source can release a whole
                // frame while more than a frame above target. Holes keep their deadlines.
                let cut = if self.wake_drift < -(SAMPLE_RATE as f64 / 1000.0)
                    && total > target_pairs + FRAME_SAMPLES
                {
                    FRAME_SAMPLES
                } else {
                    FRAME_SAMPLES / 2
                };
                let before = self.buffered_pairs();
                let excess = (total - target_pairs).min(cut);
                self.trim_to(before.saturating_sub(excess), now);
                let removed = before
                    .saturating_sub(self.buffered_pairs())
                    .min(self.restore_budget);
                self.restore_budget -= removed;
                self.restore_pairs += removed;
            } else if self.playing
                && self.fast_wake(now)
                && !self.after_network_stall(now)
                && self.queued_audio(1)
            {
                // The minimum transit in the last clock window puts the next packet
                // on the receiver's clock. Include its decoded prefix and device FIFO.
                if let Some(age) = self
                    .next_seq
                    .and_then(|seq| self.clock.packet_age(seq, now))
                {
                    let age = age + self.pcm.len() / CHANNELS + playback_pairs;
                    // Keep the headroom estimated from recent radio stalls above target.
                    let limit = target_pairs + self.wake_guard;
                    let cut = age.saturating_sub(limit).min(FRAME_SAMPLES / 4);
                    if cut > 0 {
                        self.trim_to(self.buffered_pairs().saturating_sub(cut), now);
                    }
                }
            }
            return false;
        }
        // Reclaim a private backlog at its source. On a shared backlog leave up
        // to half the budget at the device so other sources retain a mixer period.
        let playback_target = playback_pairs.min(crate::BUFFER_TARGET / 2);
        self.trim_to(target_pairs.saturating_sub(playback_target), now);
        playback_pairs > playback_target
    }

    pub(crate) fn wait_for_capture(&self, fifo: usize, request: usize, now: Instant) -> bool {
        // A sender that has cut old capture frames can wake unevenly. While
        // already-mixed audio covers the next device request, keep the source's
        // next packet eligible instead of committing PLC early.
        self.playing
            && self.queue.is_empty()
            && self.pcm.len() < FRAME_FLOATS
            && fifo >= FRAME_SAMPLES.max(request)
            && self
                .last_packet_at
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(100))
            && self
                .capture_gap
                .is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(10))
    }

    fn queued_audio(&self, offset: u32) -> bool {
        self.next_seq
            .and_then(|seq| self.queue.get(&seq.wrapping_add(offset)))
            .is_some_and(|(packet, _, _)| !packet.is_silence_end())
    }

    pub(crate) fn ready_to_mix(&self) -> bool {
        // Clock matching can shorten the next packet by at most two stereo pairs.
        self.playing
            && self.queued_audio(0)
            && (!self.clock.adjusting()
                || self.clock.window > 0
                    && (self.pcm.len() >= 2 * CHANNELS || self.queued_audio(1)))
    }

    fn regular_clock(&self) -> bool {
        !self.clock.adjusting()
            && self
                .last_packet_at
                .zip(self.regular_since)
                .is_some_and(|(now, since)| {
                    now.saturating_duration_since(since) >= Duration::from_secs(4)
                })
    }

    pub(crate) fn playback_lookahead(&self) -> usize {
        // Keep the rebuilt startup margin in the FIFO until two transit
        // windows distinguish clock skew from the initial packet reordering.
        if self.clock.window < 2 && self.clock.applied < 0.0 {
            return 0;
        }
        if self.clock.adjusting()
            && self.clock.headroom > 0.0
            && self.stats.prefill_frames > MIN_JITTER_FRAMES
        {
            // Uneven startup left an extra packet at the source. The device can
            // expose two thirds of its two prefetched blocks while that guard is active.
            FRAME_SAMPLES * 4 / 3
        } else if self.regular_clock() && self.jitter_ms < 0.5 && self.loss_ewma < 0.1
            || self.clock.adjusting()
            || self
                .last_packet_at
                .is_some_and(|at| self.after_network_stall(at))
            || self.extra_startup && (self.regular_clock() || self.loss_ewma > 1.0)
            || self.restored_priming && self.clock.window >= 4
        {
            crate::PLAYBACK_ADVANCE
        } else {
            0
        }
    }

    /// Pop and decode one 10 ms stereo frame into `out`.
    pub fn pop_frame(&mut self, out: &mut [f32; FRAME_FLOATS], now: Instant) -> PopOutcome {
        self.output_deadlines.clear();
        let outcome = self.pop_inner(out, now);
        self.block_deadline = self.output_deadlines.earliest();
        if self.block_deadline.is_some_and(|d| d <= now) {
            self.stats.expired_blocks += 1;
        }
        outcome
    }

    fn pop_inner(&mut self, out: &mut [f32; FRAME_FLOATS], now: Instant) -> PopOutcome {
        let mut outcome = PopOutcome::Decoded;
        while self.pcm.len() < FRAME_FLOATS {
            // A fractional read may need only a prefix of the next packet. With no
            // evidence of a sequence gap, stretch the real tail and keep that packet
            // eligible for its next deadline. Charge the extension to the source clock.
            let tail = if self.stable_frames > 0
                && self.fast_wake(now)
                && self.last_packet_at.is_some_and(|at| {
                    now.saturating_duration_since(at) >= Duration::from_millis(25)
                }) {
                // A stalled radio can still play the real tail with a 64-pair splice window.
                64 * CHANNELS
            } else {
                FRAME_FLOATS / 2
            };
            if self.clock.adjusting() && self.pcm.len() >= tail && self.queue.is_empty() {
                crate::playback::extend_stereo(&self.pcm, out);
                let missing = ((FRAME_FLOATS - self.pcm.len()) / CHANNELS) as f64;
                self.clock.applied += missing;
                self.clock.late_margin = true;
                self.stretch_deadlines(now);
                self.pcm.clear();
                self.trimmed_priming = false;
                return PopOutcome::Decoded;
            }
            // A trim needs a small prefix of the next packet in this callback. If it has
            // not arrived, return that margin once using the buffered audio, then decode the
            // late packet on the next tick. The untrimmed stream keeps its full prefill.
            if self.trimmed_priming && self.queue.is_empty() && !self.pcm.is_empty() {
                resize_stereo(&self.pcm, out);
                self.stretch_deadlines(now);
                self.pcm.clear();
                self.trimmed_priming = false;
                self.stats.priming_recoveries += 1;
                self.restored_priming = true;
                return PopOutcome::Decoded;
            }
            let priming = self.fresh_decoder
                && self.next_seq == Some(0)
                && self.queued_audio(1)
                && self.target_frames == MIN_JITTER_FRAMES;
            self.decoded_deadline = None;
            outcome = self.decode_next(out, now);
            let deadline = self.decoded_deadline.unwrap_or(now + PLAYOUT_BUDGET);
            if outcome == PopOutcome::Silence {
                let tail = self.pcm.len();
                out[..tail].copy_from_slice(&self.pcm);
                self.output_deadlines.append(&mut self.pcm_deadlines);
                self.output_deadlines
                    .push(FRAME_FLOATS - tail, now + PLAYOUT_BUDGET);
                self.pcm.clear();
                self.trimmed_priming = false;
                return if tail > 0 {
                    PopOutcome::Decoded
                } else {
                    outcome
                };
            }
            self.fresh_decoder = false;
            if priming && outcome == PopOutcome::Decoded {
                // The v4 Opus encoder has 6.5 ms of startup lookahead.
                // At regular startup spend only the measured tick slack.
                let slack = now.saturating_duration_since(self.last_packet_at.unwrap());
                let samples = ((slack.as_secs_f64() * SAMPLE_RATE as f64) as usize)
                    .saturating_sub(SAMPLE_RATE as usize / 2000)
                    .min(SAMPLE_RATE as usize * 3 / 2000);
                self.extra_startup |= samples < SAMPLE_RATE as usize * 3 / 2000;
                if samples > 0 {
                    self.pcm.extend_from_slice(&out[samples * CHANNELS..]);
                    self.pcm_deadlines
                        .push(FRAME_FLOATS - samples * CHANNELS, deadline);
                    self.trimmed_priming = true;
                    continue;
                }
            }
            // At most two stereo samples per packet (0.42%). Keep the fractional part so
            // sub-sample corrections at typical crystal offsets accumulate without bias.
            if self.jitter_ms > 1.0 && self.clock.drift.abs() > SAMPLE_RATE as f64 / 1000.0 {
                let full = FRAME_SAMPLES as f64;
                // With an extra startup packet, keep three quarters of a block for
                // fractional reads and grow back to the full block as jitter rises.
                self.clock.headroom = if self.stats.prefill_frames > MIN_JITTER_FRAMES {
                    (self.jitter_ms * 2.0 * f64::from(SAMPLE_RATE) / 1000.0)
                        .clamp(full * 0.75, full)
                } else {
                    full
                };
            }
            // A private cut advances playout. Once the re-anchored clock has two
            // transit windows, let its usual two-pair slew rebuild the measured reserve.
            if self.restore_pairs > 0 && self.clock.window >= 2 {
                self.clock.applied -= std::mem::take(&mut self.restore_pairs) as f64;
            }
            let samples = self.clock.frame_samples();
            if samples == FRAME_SAMPLES {
                if self.pcm.is_empty() {
                    self.output_deadlines.push(FRAME_FLOATS, deadline);
                    return outcome;
                }
                self.pcm.extend_from_slice(out);
                self.pcm_deadlines.push(FRAME_FLOATS, deadline);
            } else {
                self.trimmed_priming = false;
                let start = self.pcm.len();
                self.pcm.resize(start + samples * CHANNELS, 0.0);
                resize_stereo(out, &mut self.pcm[start..]);
                self.pcm_deadlines.push(samples * CHANNELS, deadline);
            }
        }
        out.copy_from_slice(&self.pcm[..FRAME_FLOATS]);
        self.pcm.drain(..FRAME_FLOATS);
        self.pcm_deadlines
            .take(FRAME_FLOATS, Some(&mut self.output_deadlines));
        outcome
    }

    fn stretch_deadlines(&mut self, now: Instant) {
        self.output_deadlines.push(
            FRAME_FLOATS,
            self.pcm_deadlines
                .earliest()
                .unwrap_or(now + PLAYOUT_BUDGET),
        );
        self.pcm_deadlines.clear();
    }

    fn trim_to(&mut self, target: usize, now: Instant) {
        let excess = self.buffered_pairs().saturating_sub(target);
        if excess == 0 {
            return;
        }
        // Decode in sequence so the Opus predictor sees every packet. Only
        // advance complete blocks; an actual hole keeps its normal FEC deadline.
        let mut deadlines = Deadlines::default();
        let mut decoded = Vec::with_capacity((excess + 2 * FRAME_SAMPLES) * CHANNELS);
        let mut frame = [0.0; FRAME_FLOATS];
        while decoded.len() / CHANNELS < excess + FRAME_SAMPLES && self.ready_to_mix() {
            self.pop_frame(&mut frame, now);
            deadlines.append(&mut self.output_deadlines);
            decoded.extend_from_slice(&frame);
        }
        decoded.append(&mut self.pcm);
        deadlines.append(&mut self.pcm_deadlines);
        let pairs = decoded.len() / CHANNELS;
        let skip = excess.min(pairs.saturating_sub(FRAME_SAMPLES));
        if skip > 0 {
            let cut = if self.fast_wake(now) || self.skewed_wake() && self.after_network_stall(now)
            {
                crate::playback::splice_quiet(&mut decoded, pairs - skip, skip, 64)
            } else {
                crate::playback::splice_stereo(&mut decoded, pairs - skip, skip, 64)
            };
            deadlines.splice(cut * CHANNELS, skip * CHANNELS, 64 * CHANNELS);
            decoded.truncate((pairs - skip) * CHANNELS);
        }
        self.pcm_deadlines = deadlines;
        self.pcm = decoded;
    }

    fn fast_wake(&self, now: Instant) -> bool {
        self.wake_drift < 0.0 && self.recent_skewed_wake(now)
    }

    fn recent_skewed_wake(&self, now: Instant) -> bool {
        self.skewed_wake()
            && self
                .burst_arrival
                .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(15))
    }

    fn skewed_wake(&self) -> bool {
        self.wake_drift.abs() > SAMPLE_RATE as f64 / 1000.0
    }

    fn after_network_stall(&self, now: Instant) -> bool {
        self.burst_arrival
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_millis(500))
    }

    fn recurring_stall_active(&self, now: Instant) -> bool {
        self.recurring_stall_until.is_some_and(|until| now < until)
    }

    /// Largest stall of the run in the last 2-4 s, in ms, capped at 120.
    fn recurring_stall_ms(&self) -> f64 {
        self.stall_peaks[0].max(self.stall_peaks[1]).min(120.0)
    }

    fn recurring_target_frames(&self, now: Instant) -> usize {
        if !self.recurring_stall_active(now) {
            return 0;
        }
        // Cover the measured recurring stall plus two frames of wake/callback margin,
        // capped at 13 frames (130 ms), below the 200 ms playout budget.
        ((self.recurring_stall_ms() / FRAME_MS as f64).ceil() as usize + 2)
            .clamp(crate::BUFFER_TARGET / FRAME_SAMPLES, 13)
    }

    fn recurring_prefill_frames(&self, now: Instant) -> usize {
        if !self.recurring_stall_active(now) {
            return INITIAL_JITTER_FRAMES;
        }
        ((self.recurring_stall_ms() / FRAME_MS as f64).ceil() as usize + 1)
            .clamp(INITIAL_JITTER_FRAMES, 11)
    }

    fn buffer_target_pairs(&self, now: Instant) -> usize {
        let frames = self.recurring_target_frames(now);
        (frames * FRAME_SAMPLES).max(crate::BUFFER_TARGET)
    }

    fn max_buffered_frames(&self, now: Instant) -> usize {
        let frames = self.recurring_target_frames(now);
        MAX_BUFFERED_FRAMES.max(frames + 2)
    }

    fn reset_clock(&mut self) {
        self.burst_arrival = None;
        self.last_stall = None;
        self.stall_run = 0;
        self.recurring_stall_until = None;
        self.stall_peaks = [0.0; 2];
        self.stall_window = None;
        self.reserve_frames = 0;
        self.return_reserve = false;
        self.timeout_drift = 0.0;
        self.wake_drift = 0.0;
        self.wake_guard = FRAME_SAMPLES;
        self.restore_budget = 0;
        self.restore_pairs = 0;
        self.over_target_since = None;
        self.recovering = false;
        self.extra_startup = false;
        self.restored_priming = false;
        self.regular_since = None;
        self.pcm.clear();
        self.pcm_deadlines.clear();
        self.trimmed_priming = false;
        self.clock = PlayoutClock::default();
    }

    fn decode_next(&mut self, out: &mut [f32; FRAME_FLOATS], now: Instant) -> PopOutcome {
        // No packet anchor during initial or post-timeout prefill.
        if self.next_seq.is_none() {
            // Keep the prefill re-armed. If a skewed radio is still asleep on
            // the next mix, supply one final attenuated PLC block to the device.
            if self.consecutive_plc == MAX_CONSECUTIVE_PLC
                && self.recent_skewed_wake(now)
                && self.decoder.decode_plc(out).is_ok()
            {
                self.decoded_deadline = self.last_good_deadline;
                self.consecutive_plc += 1;
                self.in_gap = true;
                self.stats.plc_frames += 1;
                self.stats.gap_frames += 1;
                for sample in out {
                    *sample *= 0.1;
                }
                self.refresh_stats(now);
                return PopOutcome::Plc;
            }
            if self.in_gap && self.is_active(now) {
                self.stats.gap_frames += 1;
            }
            out.fill(0.0);
            self.refresh_stats(now);
            return PopOutcome::Silence;
        }

        // Wait until initial prefill reaches the active prefill target before starting playout.
        if !self.playing {
            let prefill = self.target_frames.max(self.recurring_prefill_frames(now));
            if self.queue.len() < prefill {
                if self.in_gap && self.is_active(now) {
                    self.stats.gap_frames += 1;
                }
                out.fill(0.0);
                self.refresh_stats(now);
                return PopOutcome::Silence;
            }
            self.playing = true;
            self.stats.prefill_frames = self.queue.len();
            // A single uneven startup interval can add a whole packet. Retain it
            // through prefill and let the device reclaim it once the source settles.
            self.extra_startup = self.stats.prefill_frames > MIN_JITTER_FRAMES;
            // Start from the earliest buffered sequence number so reordered first packets play in order.
            if let Some(first_seq) = self.first_queued() {
                self.next_seq = Some(first_seq);
            }
        }

        let seq = self.next_seq.unwrap();
        #[cfg(test)]
        crate::playback::latency::record_deadline(seq, now);

        // 1. Happy path: exact frame `seq` is in the buffer.
        if let Some((packet, arrived, deadline)) = self.queue.remove(&seq) {
            self.decoded_deadline = Some(deadline);
            self.last_good_deadline = Some(deadline);
            self.next_seq = Some(seq.wrapping_add(1));
            self.consecutive_plc = 0;
            self.timeout_drift = 0.0;

            if packet.is_silence_end() {
                // Clean transition to digital silence: don't run PLC; re-arm prefill on next audio.
                self.target_frames = INITIAL_JITTER_FRAMES;
                out.fill(0.0);
                self.playing = false;
                self.in_gap = false;
                self.next_seq = self.first_queued();
                self.restore_budget = 0;
                self.restore_pairs = 0;
                self.wake_drift = 0.0;
                self.wake_guard = FRAME_SAMPLES;
                self.clock = PlayoutClock::default();
                self.refresh_stats(now);
                return PopOutcome::Silence;
            }

            self.loss_ewma *= 0.96;
            self.stable_frames = self.stable_frames.saturating_add(1);
            // Gradually shrink target depth toward jitter floor after ~2 s of clean playout.
            if self.stable_frames >= 200 {
                self.stable_frames = 0;
                if self.jitter_ms < 0.5 {
                    self.clock.headroom = 0.0;
                }
                let jitter_floor = (((self.jitter_ms * 2.0) / FRAME_MS as f64).ceil() as usize)
                    .clamp(MIN_JITTER_FRAMES, MAX_JITTER_FRAMES)
                    .max(if self.recurring_stall_active(now) {
                        self.recurring_prefill_frames(now).min(MAX_JITTER_FRAMES)
                    } else {
                        0
                    });
                if self.target_frames > jitter_floor {
                    self.target_frames -= 1;
                    if !self.recurring_stall_active(now)
                        && self.clock.applied == 0.0
                        && self.queue.len() > self.target_frames
                    {
                        if let Some(oldest) = self.first_queued() {
                            self.queue.remove(&oldest);
                            self.next_seq = Some(oldest.wrapping_add(1));
                        }
                    }
                }
            }

            if self.decoder.decode_frame(&packet.payload, out).is_ok() {
                let residence = now.saturating_duration_since(arrived).as_secs_f64() * 1000.0
                    + (self.pcm.len() / CHANNELS) as f64 * 1000.0 / f64::from(SAMPLE_RATE);
                self.in_gap = false;
                self.stats.residence_ms = residence;
                self.stats.decoded_frames += 1;
                self.refresh_stats(now);
                return PopOutcome::Decoded;
            } else {
                self.in_gap = true;
                self.stats.gap_frames += 1;
                out.fill(0.0);
                self.refresh_stats(now);
                return PopOutcome::Silence;
            }
        }

        // 2. Missing frame `seq`: check if `seq + 1` is already buffered for in-band FEC!
        let next_after = seq.wrapping_add(1);
        if let Some((packet, _, deadline)) = self.queue.get(&next_after) {
            if packet.has_fec()
                && !packet.is_silence_end()
                && self.decoder.decode_fec(&packet.payload, out).is_ok()
            {
                self.decoded_deadline = Some(*deadline - Duration::from_millis(FRAME_MS as u64));
                self.next_seq = Some(next_after);
                self.consecutive_plc = 0;
                self.in_gap = false;
                self.stable_frames = 0;
                self.loss_ewma = self.loss_ewma * 0.96 + 4.0;
                self.stats.fec_frames += 1;
                self.refresh_stats(now);
                return PopOutcome::Fec;
            }
        }

        if self.clock.adjusting() && self.queue.is_empty() {
            self.clock.late_margin = true;
        }
        // 3. Missing frame with no FEC available -> Opus PLC up to MAX_CONSECUTIVE_PLC frames.
        self.stable_frames = 0;
        self.loss_ewma = self.loss_ewma * 0.96 + 4.0;
        if self.consecutive_plc < MAX_CONSECUTIVE_PLC {
            self.consecutive_plc += 1;
            self.next_seq = Some(seq.wrapping_add(1));
            self.bump_target_up();
            if self.decoder.decode_plc(out).is_ok() {
                self.decoded_deadline = self.last_good_deadline;
                // Gentle fade-out on extended PLC bursts (frames 4..=6) to prevent buzzing.
                if self.consecutive_plc >= 4 {
                    let gain = (1.0 - (self.consecutive_plc - 3) as f32 * 0.25).max(0.1);
                    for s in out.iter_mut() {
                        *s *= gain;
                    }
                }
                self.in_gap = true;
                self.stats.plc_frames += 1;
                self.stats.gap_frames += 1;
                if self.queue.is_empty() && self.consecutive_plc == MAX_CONSECUTIVE_PLC {
                    self.playing = false;
                    self.next_seq = None;
                    self.timeout_drift = self.clock.drift;
                    self.clock = PlayoutClock::default();
                }
                self.refresh_stats(now);
                return PopOutcome::Plc;
            }
        }

        // Extended drought (> 60 ms) -> stop playing, output silence, re-arm prefill on resume.
        out.fill(0.0);
        self.playing = false;
        self.in_gap = true;
        if self.is_active(now) {
            self.stats.gap_frames += 1;
        }
        self.next_seq = self.first_queued();
        self.consecutive_plc = 0;
        self.clock = PlayoutClock::default();
        self.refresh_stats(now);
        PopOutcome::Silence
    }

    /// Current live statistics for this source.
    pub fn stats(&self, now: Instant) -> SourceJitterStats {
        let mut s = self.stats;
        s.buffered_pairs = self.buffered_pairs();
        s.reserve_ms = (self.reserve_frames * FRAME_MS) as f64;
        s.active = self.is_active(now);
        s
    }

    /// Returns `true` if this source received a packet within the last 1.5 seconds.
    pub fn is_active(&self, now: Instant) -> bool {
        self.last_packet_at
            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(1500))
    }

    /// Current adaptive buffer depth in frames.
    pub fn target_frames(&self) -> usize {
        self.target_frames
    }

    fn bump_target_up(&mut self) {
        if self.target_frames < MAX_JITTER_FRAMES {
            self.target_frames += 1;
        }
    }

    fn first_queued(&self) -> Option<u32> {
        let next = self.next_seq?;
        self.queue
            .keys()
            .copied()
            .min_by_key(|&seq| seq_diff(seq, next))
    }

    fn refresh_stats(&mut self, now: Instant) {
        self.stats.buffer_latency_ms = (self.target_frames * FRAME_MS) as f64;
        self.stats.jitter_ms = (self.jitter_ms * 10.0).round() / 10.0;
        self.stats.loss_percent = (self.loss_ewma.clamp(0.0, 100.0) * 10.0).round() / 10.0;
        self.stats.active = self.is_active(now);
    }
}

/// Interpolate stereo pairs together, preserving both endpoints of the decoded block.
fn resize_stereo(input: &[f32], output: &mut [f32]) {
    let (src, _) = input.as_chunks::<CHANNELS>();
    let (dst, _) = output.as_chunks_mut::<CHANNELS>();
    let last = src.len() - 1;
    let step = last as f32 / (dst.len() - 1) as f32;
    for (i, stereo) in dst.iter_mut().enumerate() {
        let pos = (i as f32 * step).min(last as f32);
        let a = pos as usize;
        let b = (a + 1).min(last);
        for (ch, value) in stereo.iter_mut().enumerate() {
            *value = src[a][ch] + (src[b][ch] - src[a][ch]) * (pos - a as f32);
        }
    }
}

/// Compare media sequence time against the sink clock. The earliest arrival in each
/// one-second window rejects queueing spikes. Using elapsed sequence time (including
/// lost packets) also keeps packet loss from being mistaken for oscillator drift.
#[derive(Default)]
struct PlayoutClock {
    anchor: Option<(u32, Instant)>,
    window: i32,
    earliest: Option<f64>,
    previous: Option<f64>,
    reference: Option<f64>,
    drift: f64,
    applied: f64,
    fraction: f64,
    /// Fractional playout can need the next packet before the old packet boundary.
    /// Stereo pairs reserved for a fractional read on an uneven link.
    headroom: f64,
    /// Four milliseconds of lookahead once a fractional read actually ran late.
    late_margin: bool,
}

impl PlayoutClock {
    fn packet_age(&self, seq: u32, now: Instant) -> Option<usize> {
        let (first, start) = self.anchor?;
        let media = f64::from(seq_diff(seq, first)) * FRAME_SAMPLES as f64;
        let elapsed = now.saturating_duration_since(start).as_secs_f64() * f64::from(SAMPLE_RATE);
        Some((elapsed - media - self.previous?).max(0.0) as usize)
    }

    fn adjusting(&self) -> bool {
        self.drift.abs() > SAMPLE_RATE as f64 / 1000.0 || self.applied != 0.0
    }

    fn margin(&self) -> f64 {
        if self.headroom > 0.0 {
            self.headroom
        } else if self.late_margin {
            FRAME_SAMPLES as f64 * 0.4
        } else {
            0.0
        }
    }

    /// Stereo pairs the slew below is still going to take out of the buffered audio.
    fn pending_cut(&self) -> usize {
        if self.adjusting() {
            (self.applied - self.drift - self.margin()).max(0.0) as usize
        } else {
            0
        }
    }

    fn frame_samples(&mut self) -> usize {
        let margin = self.margin();
        if self.adjusting() {
            self.fraction += ((self.drift + margin - self.applied) / 100.0).clamp(-2.0, 2.0);
        }
        let adjust = self.fraction.round();
        self.fraction -= adjust;
        self.applied += adjust;
        (FRAME_SAMPLES as isize + adjust as isize) as usize
    }

    fn observe(&mut self, seq: u32, now: Instant) {
        let (first, start) = *self.anchor.get_or_insert((seq, now));
        let frames = seq_diff(seq, first);
        let window = frames.div_euclid(100);
        if window < self.window {
            return;
        }
        let elapsed = now.saturating_duration_since(start).as_secs_f64() * SAMPLE_RATE as f64;
        let offset = elapsed - f64::from(frames) * FRAME_SAMPLES as f64;
        if window > self.window {
            if let Some(min) = self.earliest.take() {
                // The minimum represents the preceding window. Project through the smoothing
                // interval as well, limiting the prediction to 500 ppm per one-second window.
                let limit = SAMPLE_RATE as f64 * 500.0 / 1e6;
                let slope = (min - self.previous.unwrap_or(min)).clamp(-limit, limit);
                self.previous = Some(min);
                self.drift = min - *self.reference.get_or_insert(min) + 2.0 * slope;
            }
            self.window = window;
        }
        self.earliest = Some(self.earliest.map_or(offset, |min| min.min(offset)));
    }
}

/// Signed sequence difference `a - b` handling `u32` wraparound.
#[inline]
fn seq_diff(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::AudioEncoder;
    use crate::packet::{FLAG_FEC_ENABLED, FLAG_SILENCE_END};
    use crate::{DEFAULT_BITRATE_BPS, FRAME_SAMPLES};
    use std::f32::consts::TAU;

    #[test]
    fn sustained_deadline_path_step_and_paused_sender_resume_decoding() {
        let packets = make_opus_packets(300, 1);
        for step in [250, 3000] {
            let mut mixer = crate::mixer::AudioMixer::new();
            let host = seam_proto::HostId::from_u128(1);
            let epoch = Instant::now();
            let mut out = [0.0; FRAME_FLOATS];
            let mut seq = 0;
            for ms in (0..3000 + step).step_by(10) {
                let now = epoch + Duration::from_millis(ms);
                if !(500..500 + step).contains(&ms) {
                    mixer.push_packet(host, packets[seq].clone(), now);
                    seq += 1;
                }
                let result = mixer.mix_into(&mut out, now);
                if (600 + step..900 + step).contains(&ms) {
                    assert_eq!(result, 0, "unconfirmed delay at {ms}");
                }
                if ms >= 1250 + step {
                    assert_eq!(result, 1, "{step} ms step at {ms}");
                    assert!(out.iter().any(|s| s.abs() > 0.01));
                }
            }
        }
    }

    #[test]
    fn regular_device_batches_play_without_recurring_concealment() {
        let packet = make_opus_packets(1, 1).pop().unwrap();
        for pairs in [480, 1024, 2048, 4096] {
            let mut mixer = crate::mixer::AudioMixer::new();
            let epoch = Instant::now();
            let mut framer = crate::capture::CaptureFrames::default();
            let chunk = vec![0.2; pairs as usize * CHANNELS];
            let duration = crate::capture::sample_duration(chunk.len());
            let mut pending = std::collections::VecDeque::new();
            let mut captured = 0;
            let mut seq = 0;
            let mut out = [0.0; FRAME_FLOATS];
            let mut warm = SourceJitterStats::default();
            for tick in 0..1000 {
                let at = epoch + Duration::from_millis(tick * 10);
                while captured + pairs <= tick * FRAME_SAMPLES as u64 {
                    captured += pairs;
                    let delivered = epoch + Duration::from_secs_f64(captured as f64 / 48_000.0);
                    framer.push_timed(&chunk, delivered - duration, delivered, |_, timing| {
                        let mut p = packet.clone();
                        p.seq = seq;
                        p.timestamp_ms = timing
                            .first_sample
                            .saturating_duration_since(epoch)
                            .as_millis() as u32;
                        pending.push_back((delivered.max(timing.encode_at), p));
                        seq += 1;
                        true
                    });
                }
                while let Some((arrival, p)) = pending.pop_front_if(|(arrival, _)| *arrival <= at) {
                    mixer.push_packet(seam_proto::HostId::from_u128(1), p, arrival);
                }
                mixer.limit_output_buffer(0, FRAME_SAMPLES, at);
                let active = mixer.mix_into(&mut out, at);
                if tick == 100 {
                    warm = mixer.source_stats(at)[0].1;
                }
                if tick > 100 {
                    assert_eq!(active, 1, "{pairs} pairs at tick {tick}");
                }
            }
            let stats = mixer.source_stats(epoch + Duration::from_secs(10))[0].1;
            assert_eq!(stats.plc_frames, warm.plc_frames, "{pairs} pairs");
        }
    }

    #[test]
    fn covered_fifo_does_not_defer_loss_after_capture_has_stopped() {
        let epoch = Instant::now();
        let mut jb = JitterBuffer::new().unwrap();
        jb.playing = true;
        jb.capture_gap = Some(epoch);
        jb.last_packet_at = Some(epoch);
        assert!(jb.wait_for_capture(480, 480, epoch));
        assert!(!jb.wait_for_capture(480, 480, epoch + Duration::from_millis(150)));
    }

    #[test]
    fn draining_delayed_packets_do_not_reanchor_and_faster_arrivals_restore_the_floor() {
        let epoch = Instant::now();
        let mut clock = MediaClock::default();
        clock.observe(0, epoch);
        for i in 1..=220 {
            let sample = epoch + Duration::from_millis(i * 10);
            let arrived = sample + Duration::from_millis(750 - i);
            let reference = clock.observe(i as u32 * 10, arrived);
            assert!(reference + PLAYOUT_BUDGET < arrived);
        }
        for i in 221..=320 {
            let sample = epoch + Duration::from_millis(i * 10);
            let arrived = sample + Duration::from_millis(530);
            let reference = clock.observe(i as u32 * 10, arrived);
            if i >= 315 {
                assert!(arrived - reference < Duration::from_millis(2));
            }
        }
        // The low-latency path overtakes delayed packets. The next in-order
        // timestamp can skip the superseded media immediately.
        let faster = epoch + Duration::from_millis(4000);
        assert_eq!(clock.observe(4000, faster), faster);
        let delayed = clock.observe(3990, faster + Duration::from_millis(300));
        assert!(delayed + PLAYOUT_BUDGET < faster + Duration::from_millis(300));
    }

    #[test]
    fn delayed_ingress_does_not_grant_old_samples_a_new_playout_budget() {
        let mut clock = MediaClock::default();
        let epoch = Instant::now();
        let start = u32::MAX - 50;
        for ms in 0..600_000u32 {
            if ms % 10 != 0 {
                continue;
            }
            let capture = epoch + Duration::from_millis(u64::from(ms));
            let excess = if ms % 10_000 < 9500 { 0 } else { 300 };
            let send = start.wrapping_add(ms);
            let arrival = capture + Duration::from_millis(excess);
            let local = clock.observe(send, arrival);
            assert!(local.saturating_duration_since(capture) < Duration::from_millis(2));
            assert_eq!(local + PLAYOUT_BUDGET < arrival, excess == 300);
        }
    }

    #[test]
    fn confirmed_idle_after_plc_timeout_resumes_at_the_floor() {
        let mut jb = JitterBuffer::new().unwrap();
        let epoch = Instant::now();
        let ms = |n| epoch + Duration::from_millis(n);
        let mut p = make_opus_packets(12, 1);
        let mut out = [0.0; FRAME_FLOATS];
        jb.push(p[0].clone(), epoch);
        jb.push(p[1].clone(), ms(10));
        for i in 0..8 {
            jb.pop_frame(&mut out, ms(10 + 10 * i));
        }
        assert!(!jb.playing && jb.target_frames() > MIN_JITTER_FRAMES);
        let mut marker = p[2].clone();
        marker.flags = FLAG_SILENCE_END;
        marker.payload.clear();
        jb.push(marker, ms(180));
        // The capture clock advanced only one frame while the host slept.
        p[3].timestamp_ms = 30;
        p[4].timestamp_ms = 40;
        jb.push(p[3].clone(), ms(3010));
        jb.push(p[4].clone(), ms(3020));
        assert_eq!(jb.target_frames(), MIN_JITTER_FRAMES);
        assert_eq!(jb.pop_frame(&mut out, ms(3020)), PopOutcome::Decoded);
        assert!(jb.block_deadline.is_some_and(|d| d > ms(3020)));
    }

    #[test]
    fn early_mix_waits_for_the_exact_packet_and_a_matched_clock() {
        let mut jb = JitterBuffer::new().unwrap();
        let packets = make_opus_packets(4, 1);
        let now = Instant::now();
        let mut pcm = [0.0; FRAME_FLOATS];
        for (i, packet) in packets.iter().take(2).enumerate() {
            jb.push(packet.clone(), now + Duration::from_millis(i as u64 * 10));
        }
        let tick = now + Duration::from_millis(10);
        assert!(!jb.ready_to_mix());
        jb.pop_frame(&mut pcm, tick);
        assert!(jb.ready_to_mix());
        jb.pop_frame(&mut pcm, tick + Duration::from_millis(10));
        jb.push(packets[3].clone(), tick + Duration::from_millis(20));
        assert!(!jb.ready_to_mix());
        jb.push(packets[2].clone(), tick + Duration::from_millis(21));
        assert!(jb.ready_to_mix());
        jb.clock.applied = 1.0;
        assert!(!jb.ready_to_mix());
    }

    #[test]
    fn playout_clock_tracks_skew_across_sequence_wrap_and_packet_loss() {
        let start = Instant::now();
        for ppm in [-400.0, 400.0] {
            let mut clock = PlayoutClock::default();
            let mut samples = 0i64;
            for i in 0..6000u32 {
                let us = f64::from(i) * 10_000.0 * (1.0 + ppm / 1e6);
                if i % 101 != 59 {
                    let jitter = Duration::from_micros(u64::from(i % 7) * 350);
                    clock.observe(
                        (u32::MAX - 150).wrapping_add(i),
                        start + Duration::from_secs_f64(us / 1e6) + jitter,
                    );
                }
                samples += clock.frame_samples() as i64 - FRAME_SAMPLES as i64;
            }
            let expected = 6000.0 * FRAME_SAMPLES as f64 * ppm / 1e6;
            assert!((samples as f64 - expected).abs() < SAMPLE_RATE as f64 / 1000.0);
        }
    }

    fn make_opus_packets(count: u32, stream_id: u16) -> Vec<AudioPacket> {
        let mut enc = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
        let mut wire = [0u8; 1024];
        let mut pkts = Vec::new();
        for seq in 0..count {
            let mut pcm = [0.0f32; FRAME_FLOATS];
            for i in 0..FRAME_SAMPLES {
                let t = (seq as usize * FRAME_SAMPLES + i) as f32 / 48_000.0;
                let s = (TAU * 440.0 * t).sin() * 0.4;
                pcm[i * 2] = s;
                pcm[i * 2 + 1] = s;
            }
            let n = enc.encode_frame(&pcm, &mut wire).unwrap();
            pkts.push(AudioPacket {
                flags: FLAG_FEC_ENABLED,
                stream_id,
                seq,
                timestamp_ms: seq * 10,
                payload: wire[..n].to_vec(),
            });
        }
        pkts
    }

    #[test]
    fn network_recovery_expires_and_ignores_sender_pauses() {
        let packets = make_opus_packets(2, 1);
        let start = Instant::now();
        let wake = start + Duration::from_millis(100);
        for (media_ms, flags, stalled) in [
            (10, 0, true),
            (-10, 0, true),
            (100, 0, false),
            (10, FLAG_SILENCE_END, false),
        ] {
            let mut jb = JitterBuffer::new().unwrap();
            let mut first = packets[0].clone();
            first.timestamp_ms = u32::MAX - 4;
            let mut next = packets[1].clone();
            next.timestamp_ms = first.timestamp_ms.wrapping_add_signed(media_ms);
            if flags == FLAG_SILENCE_END {
                next.flags = flags;
                next.payload.clear();
            }
            jb.push(first, start);
            jb.push(next, wake);
            assert_eq!(jb.after_network_stall(wake), stalled);
            assert!(!jb.after_network_stall(wake + Duration::from_millis(500)));
        }
    }

    #[test]
    fn skewed_wakes_only_revisit_concealment_in_the_current_stream() {
        let mut jb = JitterBuffer::new().unwrap();
        let start = Instant::now();
        let mut packet = make_opus_packets(1, 1).pop().unwrap();
        packet.seq = u32::MAX - 4;
        jb.push(packet.clone(), start);
        jb.queue.clear();
        jb.playing = true;
        jb.next_seq = Some(2);
        jb.consecutive_plc = 3;
        jb.clock.drift = -96.0;

        packet.seq = u32::MAX;
        packet.timestamp_ms = 10;
        jb.push(packet.clone(), start + Duration::from_millis(100));
        assert_eq!(jb.next_seq, Some(u32::MAX));
        assert_eq!(jb.consecutive_plc, 0);

        // Another wake before a decode must not replay a real frame before the gap.
        packet.seq -= 1;
        packet.timestamp_ms = 0;
        jb.push(packet.clone(), start + Duration::from_millis(200));
        assert_eq!(jb.next_seq, Some(u32::MAX));
        assert_eq!(jb.stats.dropped_packets, 1);

        // Closely spaced stalls call for more headroom, bounded at two frames.
        assert_eq!(jb.wake_guard, FRAME_SAMPLES * 2);
        jb.restore_pairs = 120;
        packet.stream_id += 1;
        jb.push(packet, start + Duration::from_millis(210));
        assert_eq!((jb.restore_budget, jb.restore_pairs), (0, 0));
        assert!(!jb.skewed_wake());
        assert_eq!(jb.wake_guard, FRAME_SAMPLES);
    }

    #[test]
    fn skewed_timeout_supplies_only_one_final_block_while_prefilling() {
        let mut jb = JitterBuffer::new().unwrap();
        let start = Instant::now();
        let mut out = [0.0; FRAME_FLOATS];
        for packet in make_opus_packets(3, 1) {
            jb.push(packet, start);
        }
        for _ in 0..3 {
            assert_eq!(jb.pop_frame(&mut out, start), PopOutcome::Decoded);
        }
        jb.wake_drift = -96.0;
        jb.burst_arrival = Some(start);
        for i in 1..=MAX_CONSECUTIVE_PLC {
            let now = start + Duration::from_millis(10 * u64::from(i));
            assert_eq!(jb.pop_frame(&mut out, now), PopOutcome::Plc);
        }
        assert!(!jb.playing);
        assert!(jb.next_seq.is_none());
        let now = start + Duration::from_millis(70);
        assert_eq!(jb.pop_frame(&mut out, now), PopOutcome::Plc);
        assert_eq!(
            jb.pop_frame(&mut out, now + Duration::from_millis(10)),
            PopOutcome::Silence
        );
        assert_eq!(jb.stats.plc_frames, 7);
    }

    #[test]
    fn late_skewed_packet_keeps_its_sequence_when_only_eight_pairs_are_missing() {
        let mut jb = JitterBuffer::new().unwrap();
        let packets = make_opus_packets(3, 1);
        let start = Instant::now();
        let tick = Duration::from_millis(FRAME_MS as u64);
        let mut out = [0.0; FRAME_FLOATS];
        for (i, packet) in packets[..2].iter().enumerate() {
            jb.push(packet.clone(), start + tick * i as u32);
        }
        jb.pop_frame(&mut out, start + tick);
        jb.pop_frame(&mut out, start + tick * 2);
        jb.clock.applied = 2464.0;
        jb.clock.drift = 2477.84;
        jb.pcm
            .extend_from_slice(&out[..FRAME_FLOATS - 8 * CHANNELS]);
        assert_eq!(
            jb.pop_frame(&mut out, start + tick * 3),
            PopOutcome::Decoded
        );
        assert_eq!(jb.next_seq, Some(2));
        assert_eq!(jb.clock.applied, 2472.0);
        jb.push(
            packets[2].clone(),
            start + tick * 3 + Duration::from_millis(1),
        );
        assert_eq!(
            jb.pop_frame(&mut out, start + tick * 4),
            PopOutcome::Decoded
        );
        let stats = jb.stats(start + tick * 4);
        assert_eq!(
            (
                stats.decoded_frames,
                stats.plc_frames,
                stats.dropped_packets
            ),
            (3, 0, 0)
        );
    }

    #[test]
    fn late_packet_after_startup_trim_uses_buffered_pcm_without_losing_sequence() {
        let mut jb = JitterBuffer::new().unwrap();
        let packets = make_opus_packets(3, 1);
        let start = Instant::now();
        let at = |us| start + Duration::from_micros(us);
        let mut pcm = [0.0; FRAME_FLOATS];
        jb.push(packets[0].clone(), at(0));
        jb.push(packets[1].clone(), at(10_000));
        assert_eq!(jb.pop_frame(&mut pcm, at(12_500)), PopOutcome::Decoded);
        assert_eq!(jb.pop_frame(&mut pcm, at(22_500)), PopOutcome::Decoded);
        assert_eq!(jb.next_seq, Some(2));
        assert_eq!(jb.stats(at(22_500)).priming_recoveries, 1);
        jb.push(packets[2].clone(), at(23_000));
        assert_eq!(jb.pop_frame(&mut pcm, at(32_500)), PopOutcome::Decoded);
        let stats = jb.stats(at(32_500));
        assert_eq!(
            (
                stats.decoded_frames,
                stats.plc_frames,
                stats.dropped_packets
            ),
            (3, 0, 0)
        );
    }

    #[test]
    fn prefill_reorders_across_sequence_wrap() {
        let mut jb = JitterBuffer::new().unwrap();
        let mut packets = make_opus_packets(3, 1);
        packets[0].seq = u32::MAX;
        packets[1].seq = 0;
        packets[2].seq = 1;
        let now = Instant::now();
        jb.push(packets[1].clone(), now);
        jb.push(packets[0].clone(), now);
        let mut frame = [0.0; FRAME_FLOATS];
        assert_eq!(jb.pop_frame(&mut frame, now), PopOutcome::Decoded);
        assert_eq!(jb.next_seq, Some(0));
        assert_eq!(jb.playback_lookahead(), 0);
        jb.push(packets[2].clone(), now);
        for next in [1, 2] {
            assert_eq!(jb.pop_frame(&mut frame, now), PopOutcome::Decoded);
            assert_eq!(jb.next_seq, Some(next));
        }
    }

    #[test]
    fn jitter_buffer_reorders_recovers_fec_and_runs_plc_on_loss() {
        let mut jb = JitterBuffer::new().unwrap();
        let pkts = make_opus_packets(12, 1);
        let t0 = Instant::now();
        let mut out = [0.0f32; FRAME_FLOATS];

        // Deliver packets 0, 2, 1 (out of order!) — prefill is 3 frames.
        jb.push(pkts[0].clone(), t0);
        assert_eq!(jb.pop_frame(&mut out, t0), PopOutcome::Silence); // prefilling
        jb.push(pkts[2].clone(), t0 + Duration::from_millis(10));
        jb.push(pkts[1].clone(), t0 + Duration::from_millis(20));

        // Now all 3 frames pop in strict sequence order 0, 1, 2!
        assert_eq!(
            jb.pop_frame(&mut out, t0 + Duration::from_millis(20)),
            PopOutcome::Decoded
        );
        assert_eq!(
            jb.pop_frame(&mut out, t0 + Duration::from_millis(30)),
            PopOutcome::Decoded
        );
        assert_eq!(
            jb.pop_frame(&mut out, t0 + Duration::from_millis(40)),
            PopOutcome::Decoded
        );

        // Drop packet 3, deliver packet 4 -> popping seq 3 should use in-band FEC from packet 4!
        jb.push(pkts[4].clone(), t0 + Duration::from_millis(40));
        assert_eq!(
            jb.pop_frame(&mut out, t0 + Duration::from_millis(50)),
            PopOutcome::Fec
        );
        // Then packet 4 decodes normally.
        assert_eq!(
            jb.pop_frame(&mut out, t0 + Duration::from_millis(60)),
            PopOutcome::Decoded
        );

        // Missing packet 5 with nothing after -> PLC!
        assert_eq!(
            jb.pop_frame(&mut out, t0 + Duration::from_millis(70)),
            PopOutcome::Plc
        );

        // Stale packet 1 arriving late is dropped.
        let before_drop = jb.stats(t0 + Duration::from_millis(70)).dropped_packets;
        jb.push(pkts[1].clone(), t0 + Duration::from_millis(75));
        assert_eq!(
            jb.stats(t0 + Duration::from_millis(75)).dropped_packets,
            before_drop + 1
        );

        let st = jb.stats(t0 + Duration::from_millis(75));
        assert_eq!(st.decoded_frames, 4);
        assert_eq!(st.fec_frames, 1);
        assert_eq!(st.plc_frames, 1);
        assert!(st.buffer_latency_ms >= 20.0 && st.buffer_latency_ms <= 80.0);
    }

    #[test]
    fn jitter_buffer_handles_silence_end_without_plc_and_drops_overflow() {
        let mut jb = JitterBuffer::new().unwrap();
        let pkts = make_opus_packets(15, 2);
        let t0 = Instant::now();
        let mut out = [0.0f32; FRAME_FLOATS];

        // Overflow: push 15 packets without popping -> capped to MAX_BUFFERED_FRAMES.
        for (i, p) in pkts.iter().enumerate() {
            jb.push(p.clone(), t0 + Duration::from_millis(i as u64 * 10));
        }
        assert!(jb.stats(t0 + Duration::from_millis(150)).dropped_packets >= 5);

        // Push silence-end marker and drain everything -> ends in Silence with zero PLC.
        let sil = AudioPacket {
            flags: FLAG_SILENCE_END,
            stream_id: 2,
            seq: 15,
            timestamp_ms: 150,
            payload: Vec::new(),
        };
        jb.push(sil, t0 + Duration::from_millis(150));

        let mut last = PopOutcome::Decoded;
        for step in 0..12 {
            last = jb.pop_frame(&mut out, t0 + Duration::from_millis(160 + step * 10));
            if last == PopOutcome::Silence {
                break;
            }
        }
        assert_eq!(last, PopOutcome::Silence);
        assert_eq!(jb.stats(t0 + Duration::from_millis(300)).plc_frames, 0);
        assert_eq!(jb.stats(t0 + Duration::from_millis(300)).gap_frames, 0);
    }

    #[test]
    fn gap_frames_counts_plc_and_drought_silence_but_not_startup_or_dtx() {
        let mut jb = JitterBuffer::new().unwrap();
        let pkts = make_opus_packets(16, 1);
        let t0 = Instant::now();
        let ms = |n| t0 + Duration::from_millis(n);
        let mut out = [0.0f32; FRAME_FLOATS];

        // Startup prefill silence is not an audible gap.
        jb.push(pkts[0].clone(), ms(0));
        assert_eq!(jb.pop_frame(&mut out, ms(0)), PopOutcome::Silence);
        jb.push(pkts[1].clone(), ms(10));
        assert_eq!(jb.pop_frame(&mut out, ms(10)), PopOutcome::Decoded);
        assert_eq!(jb.pop_frame(&mut out, ms(20)), PopOutcome::Decoded);
        assert_eq!(jb.stats(ms(20)).gap_frames, 0);

        // Clean DTX silence and idle ticks are not audible gaps.
        let sil = AudioPacket {
            flags: FLAG_SILENCE_END,
            stream_id: 1,
            seq: 2,
            timestamp_ms: 20,
            payload: Vec::new(),
        };
        jb.push(sil, ms(20));
        assert_eq!(jb.pop_frame(&mut out, ms(30)), PopOutcome::Silence);
        assert_eq!(jb.pop_frame(&mut out, ms(40)), PopOutcome::Silence);
        assert_eq!(jb.stats(ms(40)).gap_frames, 0);

        // Resume cleanly after DTX, then hit a mid-stream drought (6 PLC + 4 silence + 1 re-prefill).
        let mut p3 = pkts[3].clone();
        p3.timestamp_ms = 100;
        let mut p4 = pkts[4].clone();
        p4.timestamp_ms = 110;
        jb.push(p3, ms(100));
        assert_eq!(jb.pop_frame(&mut out, ms(100)), PopOutcome::Silence);
        jb.push(p4, ms(110));
        assert_eq!(jb.pop_frame(&mut out, ms(110)), PopOutcome::Decoded);
        assert_eq!(jb.pop_frame(&mut out, ms(120)), PopOutcome::Decoded);
        assert_eq!(jb.stats(ms(120)).gap_frames, 0);

        for i in 0..MAX_CONSECUTIVE_PLC {
            assert_eq!(
                jb.pop_frame(&mut out, ms(130 + u64::from(i) * 10)),
                PopOutcome::Plc
            );
        }
        for i in 0..4 {
            assert_eq!(
                jb.pop_frame(&mut out, ms(190 + i * 10)),
                PopOutcome::Silence
            );
        }
        // First returning packet arrives while re-prefilling (still silent -> counted as gap).
        let mut p_ret = pkts[12].clone();
        p_ret.timestamp_ms = 190;
        jb.push(p_ret, ms(230));
        assert_eq!(jb.pop_frame(&mut out, ms(230)), PopOutcome::Silence);
        let st = jb.stats(ms(230));
        assert_eq!(st.plc_frames, u64::from(MAX_CONSECUTIVE_PLC));
        assert_eq!(st.gap_frames, u64::from(MAX_CONSECUTIVE_PLC) + 5);

        // Once enough packets arrive to resume, gap_frames stops growing.
        for i in 1..4 {
            let mut p = pkts[12 + i].clone();
            p.timestamp_ms = 190 + (i as u32) * 10;
            jb.push(p, ms(230 + i as u64 * 10));
        }
        assert_eq!(jb.pop_frame(&mut out, ms(260)), PopOutcome::Decoded);
        assert_eq!(jb.stats(ms(260)).gap_frames, st.gap_frames);
    }
}
