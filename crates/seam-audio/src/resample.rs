//! Low-latency stereo `f32` channel adapter and cubic-Hermite sample rate converter.
//!
//! Converts arbitrary OS capture formats (mono, stereo, surround, 44.1/48/96/192 kHz) into
//! 48 kHz interleaved stereo `f32`, and vice versa for output devices running at non-48 kHz rates.

/// Stateful streaming stereo resampler using 4-point Catmull-Rom (cubic Hermite) interpolation.
pub struct StereoResampler {
    in_rate: u32,
    out_rate: u32,
    /// Step in input frames per output frame (`in_rate / out_rate`).
    step: f64,
    /// Fractional read cursor within `history`.
    pos: f64,
    /// Stereo sample history `[L0, R0, L1, R1, ...]` retaining 3 trailing frames across calls.
    history: Vec<[f32; 2]>,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let in_rate = in_rate.max(8_000);
        let out_rate = out_rate.max(8_000);
        Self {
            in_rate,
            out_rate,
            step: f64::from(in_rate) / f64::from(out_rate),
            pos: 1.0,
            // Seed with two zero frames so cubic interpolation has valid `i-1` and `i` on first call.
            history: vec![[0.0, 0.0], [0.0, 0.0]],
        }
    }

    /// Device format change. The interpolation history belongs to the old clock.
    pub fn set_input_rate(&mut self, rate: u32) {
        if rate != self.in_rate {
            *self = Self::new(rate, self.out_rate);
        }
    }

    #[inline]
    pub fn in_rate(&self) -> u32 {
        self.in_rate
    }

    #[inline]
    pub fn out_rate(&self) -> u32 {
        self.out_rate
    }

    /// Convert `input` (interleaved `in_channels` at `self.in_rate`) into stereo interleaved `f32`
    /// at `self.out_rate`, appending samples to `out`.
    pub fn process_interleaved(&mut self, input: &[f32], in_channels: usize, out: &mut Vec<f32>) {
        if input.is_empty() || in_channels == 0 {
            return;
        }
        let in_frames = input.len() / in_channels;
        if in_frames == 0 {
            return;
        }

        // Zero-cost passthrough when rate and channel count already match.
        if self.in_rate == self.out_rate && in_channels == 2 {
            out.extend_from_slice(&input[..in_frames * 2]);
            return;
        }

        // Convert incoming frames to stereo and append to history.
        self.history.reserve(in_frames);
        for f in 0..in_frames {
            let base = f * in_channels;
            let stereo = match in_channels {
                1 => {
                    let s = sanitize(input[base]);
                    [s, s]
                }
                2 => [sanitize(input[base]), sanitize(input[base + 1])],
                _ => {
                    // Downmix multi-channel (e.g. 5.1/7.1) by folding center/surround gently into L/R.
                    let mut l = sanitize(input[base]);
                    let mut r = sanitize(input[base + 1]);
                    if in_channels >= 3 {
                        let c = sanitize(input[base + 2]) * 0.707;
                        l += c;
                        r += c;
                    }
                    // Remaining channels (skip LFE at index 3 if 6+ channels): fold pairs into L/R.
                    let start = if in_channels >= 6 { 4 } else { 3 };
                    let mut ch = start;
                    while ch + 1 < in_channels {
                        l += sanitize(input[base + ch]) * 0.5;
                        r += sanitize(input[base + ch + 1]) * 0.5;
                        ch += 2;
                    }
                    [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
                }
            };
            self.history.push(stereo);
        }

        // Fast path when only channel conversion was needed.
        if self.in_rate == self.out_rate {
            for frame in self.history.drain(2..) {
                out.push(frame[0]);
                out.push(frame[1]);
            }
            return;
        }

        // Cubic Hermite interpolation requires `idx - 1`, `idx`, `idx + 1`, `idx + 2`.
        let max_pos = (self.history.len().saturating_sub(3)) as f64;
        while self.pos < max_pos {
            let idx = self.pos as usize;
            let frac = (self.pos - idx as f64) as f32;
            let p0 = self.history[idx - 1];
            let p1 = self.history[idx];
            let p2 = self.history[idx + 1];
            let p3 = self.history[idx + 2];
            out.push(hermite(p0[0], p1[0], p2[0], p3[0], frac));
            out.push(hermite(p0[1], p1[1], p2[1], p3[1], frac));
            self.pos += self.step;
        }

        // Discard consumed history frames while keeping at least 1 frame before `pos`.
        let consume = (self.pos as usize).saturating_sub(1);
        if consume > 0 && consume < self.history.len() {
            self.history.drain(..consume);
            self.pos -= consume as f64;
        }
    }
}

#[inline]
fn sanitize(s: f32) -> f32 {
    if s.is_finite() {
        s.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn hermite(y0: f32, y1: f32, y2: f32, y3: f32, t: f32) -> f32 {
    let c0 = y1;
    let c1 = 0.5 * (y2 - y0);
    let c2 = y0 - 2.5 * y1 + 2.0 * y2 - 0.5 * y3;
    let c3 = 0.5 * (y3 - y0) + 1.5 * (y1 - y2);
    (((c3 * t + c2) * t + c1) * t + c0).clamp(-1.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_44100_to_48000_produces_expected_length_and_finite_samples() {
        let mut rs = StereoResampler::new(44_100, 48_000);
        // 1 second of 44.1 kHz stereo 440 Hz sine wave in 441-frame chunks.
        let mut total_out = Vec::new();
        for chunk_idx in 0..100 {
            let mut chunk = Vec::with_capacity(441 * 2);
            for i in 0..441 {
                let n = chunk_idx * 441 + i;
                let s = (std::f32::consts::TAU * 440.0 * n as f32 / 44_100.0).sin() * 0.5;
                chunk.push(s);
                chunk.push(-s);
            }
            rs.process_interleaved(&chunk, 2, &mut total_out);
        }
        let out_frames = total_out.len() / 2;
        assert!(
            (47_980..=48_020).contains(&out_frames),
            "expected ~48000 stereo frames, got {out_frames}"
        );
        assert!(total_out.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn device_rate_change_stops_producing_excess_media() {
        let mut stale = StereoResampler::new(44_100, 48_000);
        let mut updated = StereoResampler::new(44_100, 48_000);
        let mut a = Vec::new();
        let mut b = Vec::new();
        // Model the aggregate switching to 480 pairs per 10 ms callback.
        for i in 0..200 {
            if i == 100 {
                updated.set_input_rate(48_000);
            }
            stale.process_interleaved(&[0.1; 960], 2, &mut a);
            updated.process_interleaved(&[0.1; 960], 2, &mut b);
        }
        assert!(a.len() - b.len() > 8_000); // More than 83 ms of extra stereo per second.
    }

    #[test]
    fn resample_passthrough_48k_stereo_is_exact() {
        let mut rs = StereoResampler::new(48_000, 48_000);
        let input = vec![0.1, -0.2, 0.3, -0.4, 0.5, -0.6];
        let mut out = Vec::new();
        rs.process_interleaved(&input, 2, &mut out);
        assert_eq!(out, input);
    }
}
