//! Multi-source stereo `f32` audio mixer with per-source adaptive jitter buffers and soft clipping.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use seam_proto::HostId;

use crate::jitter::{JitterBuffer, PopOutcome, SourceJitterStats};
use crate::packet::AudioPacket;
use crate::FRAME_FLOATS;

/// Idle duration after which a silent/disconnected source is pruned from the mixer.
const SOURCE_STALE_TIMEOUT: Duration = Duration::from_secs(10);

/// Summary of one mixed 10 ms frame across all active sources.
#[derive(Debug, Clone, Default)]
pub struct MixStats {
    pub active_sources: usize,
    pub per_source: Vec<(HostId, SourceJitterStats)>,
}

/// Multi-source audio mixer owned by the sink's dedicated decode/mix thread.
pub struct AudioMixer {
    sources: HashMap<HostId, JitterBuffer>,
    scratch: [f32; FRAME_FLOATS],
    deadline: Option<Instant>,
    wait_for_capture: bool,
    handoff_delay: Duration,
}

impl Default for AudioMixer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioMixer {
    pub fn new() -> Self {
        Self {
            sources: HashMap::new(),
            scratch: [0.0f32; FRAME_FLOATS],
            deadline: None,
            wait_for_capture: false,
            handoff_delay: Duration::ZERO,
        }
    }

    /// Feed an incoming decoded [`AudioPacket`] from peer `from`.
    pub fn push_packet(&mut self, from: HostId, pkt: AudioPacket, now: Instant) {
        if pkt.flags == crate::packet::FLAG_TIMING_REPORT {
            if let Some(source) = self.sources.get_mut(&from) {
                source.push(pkt, now);
            }
            return;
        }
        // The transport supplies an authenticated member ID for every source.
        let source = match self.sources.entry(from) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => match JitterBuffer::new() {
                Ok(jb) => e.insert(jb),
                Err(err) => {
                    tracing::warn!(%from, error = %err, "failed to create Opus decoder for source");
                    return;
                }
            },
        };
        source.push(pkt, now);
    }

    /// Immediately remove a disconnected peer's audio source.
    pub fn remove_source(&mut self, from: HostId) {
        self.sources.remove(&from);
    }

    /// Clear all sources (e.g. when leaving a Space or switching output host).
    pub fn clear(&mut self) {
        self.sources.clear();
    }

    /// Whether every source can supply its next whole PCM block without waiting for a packet.
    pub fn ready_to_mix(&self) -> bool {
        !self.sources.is_empty() && self.sources.values().all(JitterBuffer::ready_to_mix)
    }

    /// A second block can move into the device FIFO once all source clocks are stable.
    pub fn early_ticks(&self) -> u32 {
        1 + u32::from(self.playback_lookahead() > 0)
    }

    /// Maximum already-decoded prefix all sources can expose at the device.
    pub fn playback_lookahead(&self) -> usize {
        self.sources
            .values()
            .map(JitterBuffer::playback_lookahead)
            .min()
            .unwrap_or(0)
    }

    /// Check each independent source together with the PCM already at playback.
    /// Return whether the shared FIFO has surplus that the device can also shorten.
    pub fn limit_buffer(&mut self, playback_pairs: usize, now: Instant) -> bool {
        self.limit_output_buffer(playback_pairs, crate::FRAME_SAMPLES, now)
    }

    pub fn limit_output_buffer(
        &mut self,
        playback_pairs: usize,
        request: usize,
        now: Instant,
    ) -> bool {
        self.handoff_delay =
            crate::capture::sample_duration((playback_pairs + request) * crate::CHANNELS);
        self.wait_for_capture = self.sources.len() == 1
            && self
                .sources
                .values()
                .any(|s| s.wait_for_capture(playback_pairs, request, now));
        let mut recover = false;
        for source in self.sources.values_mut() {
            recover |= source.limit_buffer(playback_pairs, now);
        }
        recover
    }

    /// Decode and mix one 10 ms stereo frame from all active sources into `out`, applying soft
    /// clipping so summing multiple loud sources never produces harsh digital distortion.
    pub fn mix_frame(&mut self, out: &mut [f32; FRAME_FLOATS], now: Instant) -> MixStats {
        let active_sources = self.mix_into(out, now);
        let mut per_source = self.source_stats(now);
        per_source.retain(|(_, st)| st.active);
        MixStats {
            active_sources,
            per_source,
        }
    }

    /// Fill the playback block without allocating a status report on every mixer tick.
    pub fn mix_into(&mut self, out: &mut [f32; FRAME_FLOATS], now: Instant) -> usize {
        out.fill(0.0);
        if std::mem::take(&mut self.wait_for_capture) {
            self.deadline = None;
            return 0;
        }
        let mut active_sources = 0usize;

        self.deadline = None;
        // After summation the DAC can only expire the entire block. Exclude
        // each stale contributor before it can impose its deadline on a peer.
        let handoff = if self.sources.len() > 1 {
            now + self.handoff_delay
        } else {
            now
        };
        self.sources.retain(|_, jb| {
            let outcome = jb.pop_frame(&mut self.scratch, now);
            if outcome != PopOutcome::Silence && jb.block_deadline.is_none_or(|d| d > handoff) {
                if let Some(end) = jb.block_deadline {
                    self.deadline = Some(self.deadline.map_or(end, |d| d.min(end)));
                }
                active_sources += 1;
                for (dst, &src) in out.iter_mut().zip(self.scratch.iter()) {
                    *dst += src;
                }
            }
            jb.is_active(now.checked_sub(SOURCE_STALE_TIMEOUT).unwrap_or(now))
        });

        // Soft-clip only when needed (transparent below 0.90, smooth tanh knee above 0.90).
        if active_sources > 1 {
            for s in out.iter_mut() {
                *s = soft_clip(*s);
            }
        } else {
            for s in out.iter_mut() {
                *s = s.clamp(-1.0, 1.0);
            }
        }

        active_sources
    }

    /// Earliest capture-clock deadline of any source used in the last mix.
    pub fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Snapshot current per-source stats without advancing playout.
    pub fn source_stats(&self, now: Instant) -> Vec<(HostId, SourceJitterStats)> {
        self.sources
            .iter()
            .map(|(&id, jb)| (id, jb.stats(now)))
            .collect()
    }
}

#[inline]
fn soft_clip(x: f32) -> f32 {
    if !x.is_finite() {
        return 0.0;
    }
    let ax = x.abs();
    if ax <= 0.90 {
        x
    } else {
        // Smooth asymptotic knee mapping [0.90, inf) -> [0.90, 1.0).
        let excess = (ax - 0.90) / 0.10;
        let shaped = 0.90 + 0.10 * excess.tanh();
        shaped.copysign(x).clamp(-1.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::AudioEncoder;
    use crate::packet::FLAG_FEC_ENABLED;
    use crate::{DEFAULT_BITRATE_BPS, FRAME_SAMPLES};
    use std::f32::consts::TAU;

    fn encode_tone(freq: f32, amp: f32, frames: u32, stream_id: u16) -> Vec<AudioPacket> {
        let mut enc = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
        let mut wire = [0u8; 1024];
        (0..frames)
            .map(|seq| {
                let mut pcm = [0.0f32; FRAME_FLOATS];
                for i in 0..FRAME_SAMPLES {
                    let t = (seq as usize * FRAME_SAMPLES + i) as f32 / 48_000.0;
                    let s = (TAU * freq * t).sin() * amp;
                    pcm[i * 2] = s;
                    pcm[i * 2 + 1] = s;
                }
                let n = enc.encode_frame(&pcm, &mut wire).unwrap();
                AudioPacket {
                    flags: FLAG_FEC_ENABLED,
                    stream_id,
                    seq,
                    timestamp_ms: seq * 10,
                    payload: wire[..n].to_vec(),
                }
            })
            .collect()
    }

    #[test]
    fn sustained_deadline_late_peer_cannot_expire_a_fresh_peers_mix() {
        let mut mixer = AudioMixer::new();
        let epoch = Instant::now();
        let packets = encode_tone(440.0, 0.4, 2, 1);
        for (i, p) in packets.iter().enumerate() {
            let at = epoch + Duration::from_millis(i as u64 * 10);
            mixer.push_packet(HostId::from_u128(1), p.clone(), at);
            mixer.push_packet(
                HostId::from_u128(2),
                p.clone(),
                at + Duration::from_millis(180),
            );
        }
        let now = epoch + Duration::from_millis(195);
        mixer.limit_output_buffer(480, 480, now);
        let mut pcm = [0.0; FRAME_FLOATS];
        assert_eq!(mixer.mix_into(&mut pcm, now), 1);
        assert!(mixer.deadline().unwrap() > now + Duration::from_millis(20));
        assert!(pcm.iter().any(|s| s.abs() > 0.01));
    }

    #[test]
    fn mixer_sums_two_sources_and_soft_clips_loud_peaks() {
        let mut mixer = AudioMixer::new();
        let host_a = HostId::from_u128(1);
        let host_b = HostId::from_u128(2);
        let pkts_a = encode_tone(440.0, 0.7, 6, 1);
        let pkts_b = encode_tone(660.0, 0.7, 6, 1);
        let t0 = Instant::now();

        for i in 0..6 {
            let at = t0 + Duration::from_millis(i as u64 * 10);
            mixer.push_packet(host_a, pkts_a[i].clone(), at);
            mixer.push_packet(host_b, pkts_b[i].clone(), at);
        }

        let mut mixed = [0.0f32; FRAME_FLOATS];
        let stats = mixer.mix_frame(&mut mixed, t0 + Duration::from_millis(60));
        assert_eq!(stats.active_sources, 2);
        assert_eq!(stats.per_source.len(), 2);
        assert!(mixed
            .iter()
            .all(|s| s.is_finite() && *s >= -1.0 && *s <= 1.0));
        let peak = mixed.iter().fold(0.0f32, |m, &s| m.max(s.abs()));
        assert!(peak > 0.5, "expected audible mixed signal, peak={peak}");
    }
}
