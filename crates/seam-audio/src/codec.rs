//! Pure-Rust Opus 48 kHz stereo 10 ms encoder and decoder (`opus1`, RFC 6716 / libopus 1.6.1).

use std::num::NonZeroU32;

use opus1::{Application, Bitrate, Channels, InbandFec, OpusDecoder, OpusEncoder, SampleRate};

use crate::{AudioError, DEFAULT_BITRATE_BPS, FRAME_FLOATS, FRAME_SAMPLES};

#[cfg(test)]
thread_local! {
    pub(crate) static DECODE_ELAPSED: std::cell::Cell<Option<std::time::Duration>> = const { std::cell::Cell::new(None) };
    pub(crate) static FEC_WITHOUT_COPY: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Opus 48 kHz stereo 10 ms frame encoder with in-band FEC enabled.
pub struct AudioEncoder {
    inner: OpusEncoder,
}

impl AudioEncoder {
    /// Create a new 48 kHz stereo Opus encoder configured for low-latency music/system audio
    /// (~112 kbit/s, in-band FEC enabled, 10% expected packet loss hint).
    pub fn new(bitrate_bps: u32) -> Result<Self, AudioError> {
        let mut inner = OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
            .map_err(|e| AudioError::Codec(e.to_string()))?;
        let bps = NonZeroU32::new(bitrate_bps.clamp(32_000, 256_000))
            .unwrap_or_else(|| NonZeroU32::new(DEFAULT_BITRATE_BPS).unwrap());
        inner.set_bitrate(Bitrate::BitsPerSecond(bps));
        let _ = inner.set_complexity(6);
        inner.set_inband_fec(InbandFec::On);
        let _ = inner.set_packet_loss_perc(10);
        Ok(Self { inner })
    }

    #[cfg(test)]
    pub(crate) fn set_bench_bitrate(&mut self, bps: u32) {
        self.inner
            .set_bitrate(Bitrate::BitsPerSecond(NonZeroU32::new(bps).unwrap()));
    }

    #[cfg(test)]
    pub(crate) fn set_loss_hint(&mut self, percent: u8) {
        self.inner.set_packet_loss_perc(percent).unwrap();
    }

    /// Encode one 10 ms stereo frame (`960` interleaved `f32` samples) into `out`, returning the
    /// number of encoded bytes.
    pub fn encode_frame(
        &mut self,
        pcm: &[f32; FRAME_FLOATS],
        out: &mut [u8],
    ) -> Result<usize, AudioError> {
        self.inner
            .encode(pcm, FRAME_SAMPLES, out)
            .map_err(|e| AudioError::Codec(e.to_string()))
    }

    /// Algorithmic delay of the configured encoder, in milliseconds.
    pub fn lookahead_ms(&self) -> f64 {
        self.inner.lookahead() as f64 * 1000.0 / f64::from(crate::SAMPLE_RATE)
    }

    /// Reset internal encoder state (e.g. after a silence gap or device change).
    pub fn reset(&mut self) {
        self.inner.reset_state();
    }
}

/// Opus 48 kHz stereo 10 ms frame decoder supporting normal decode, in-band FEC recovery, and PLC.
pub struct AudioDecoder {
    inner: OpusDecoder,
}

impl AudioDecoder {
    pub fn new() -> Result<Self, AudioError> {
        let inner = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo)
            .map_err(|e| AudioError::Codec(e.to_string()))?;
        Ok(Self { inner })
    }

    /// Decode a received Opus packet into one 10 ms stereo frame (`960` interleaved `f32`s).
    pub fn decode_frame(
        &mut self,
        packet: &[u8],
        out: &mut [f32; FRAME_FLOATS],
    ) -> Result<usize, AudioError> {
        #[cfg(test)]
        let begin = DECODE_ELAPSED.get().map(|_| std::time::Instant::now());
        let decoded = self
            .inner
            .decode(packet, FRAME_SAMPLES, out)
            .map_err(|e| AudioError::Codec(e.to_string()));
        #[cfg(test)]
        if let Some(begin) = begin {
            DECODE_ELAPSED.set(
                DECODE_ELAPSED
                    .get()
                    .map(|elapsed| elapsed + begin.elapsed()),
            );
        }
        decoded
    }

    /// Recover a lost frame from the in-band FEC data carried inside the *following* Opus packet.
    pub fn decode_fec(
        &mut self,
        next_packet: &[u8],
        out: &mut [f32; FRAME_FLOATS],
    ) -> Result<usize, AudioError> {
        #[cfg(test)]
        if opus1::packet::has_lbrr(next_packet) == Ok(false) {
            FEC_WITHOUT_COPY.set(FEC_WITHOUT_COPY.get() + 1);
        }
        self.inner
            .decode_fec(next_packet, FRAME_SAMPLES, out)
            .map_err(|e| AudioError::Codec(e.to_string()))
    }

    /// Generate a packet-loss concealment (PLC) frame when a packet is missing and no FEC is
    /// available.
    pub fn decode_plc(&mut self, out: &mut [f32; FRAME_FLOATS]) -> Result<usize, AudioError> {
        self.inner
            .decode(&[], FRAME_SAMPLES, out)
            .map_err(|e| AudioError::Codec(e.to_string()))
    }

    /// Reset internal decoder state (e.g. on stream restart).
    pub fn reset(&mut self) {
        self.inner.reset_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f32::consts::TAU;

    fn sine_frame(freq_l: f32, freq_r: f32, start_sample: usize) -> [f32; FRAME_FLOATS] {
        let mut pcm = [0.0f32; FRAME_FLOATS];
        for i in 0..FRAME_SAMPLES {
            let t = (start_sample + i) as f32 / 48_000.0;
            pcm[i * 2] = (TAU * freq_l * t).sin() * 0.4;
            pcm[i * 2 + 1] = (TAU * freq_r * t).sin() * 0.4;
        }
        pcm
    }

    fn rms(samples: &[f32]) -> f32 {
        let sum: f32 = samples.iter().map(|s| s * s).sum();
        (sum / samples.len() as f32).sqrt()
    }

    #[test]
    fn opus_codec_roundtrip_and_plc_and_fec() {
        let mut enc = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
        let mut dec = AudioDecoder::new().unwrap();
        let mut wire = [0u8; 1024];
        let mut decoded = [0.0f32; FRAME_FLOATS];

        // Warm up encoder/decoder over 10 frames of 440 Hz / 660 Hz stereo sine wave.
        let mut encoded_packets = Vec::new();
        for f in 0..10 {
            let pcm = sine_frame(440.0, 660.0, f * FRAME_SAMPLES);
            let n = enc.encode_frame(&pcm, &mut wire).unwrap();
            assert!(n > 10 && n < 400, "unexpected 10ms opus packet size: {n}");
            encoded_packets.push(wire[..n].to_vec());
            let samples = dec.decode_frame(&wire[..n], &mut decoded).unwrap();
            assert_eq!(samples, FRAME_SAMPLES);
        }

        // Decoded signal should have non-trivial energy matching input (~0.28 RMS).
        let energy = rms(&decoded);
        assert!(
            energy > 0.15 && energy < 0.45,
            "decoded RMS out of range: {energy}"
        );

        // PLC produces a valid finite frame of FRAME_SAMPLES.
        let mut plc_out = [0.0f32; FRAME_FLOATS];
        let plc_n = dec.decode_plc(&mut plc_out).unwrap();
        assert_eq!(plc_n, FRAME_SAMPLES);
        assert!(plc_out.iter().all(|s| s.is_finite()));

        // FEC decode from the next packet produces a valid finite frame.
        let mut fec_out = [0.0f32; FRAME_FLOATS];
        let fec_n = dec
            .decode_fec(encoded_packets.last().unwrap(), &mut fec_out)
            .unwrap();
        assert_eq!(fec_n, FRAME_SAMPLES);
        assert!(fec_out.iter().all(|s| s.is_finite()));
    }
}
