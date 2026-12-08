//! Digital silence detection (DTX) with hangover and instant resume.

/// Peak amplitude threshold below which a 10 ms frame is considered digital silence (~ -72 dBFS).
pub const SILENCE_PEAK_THRESHOLD: f32 = 2.5e-4;

/// Number of silent 10 ms frames to keep transmitting after active audio ends (150 ms hangover)
/// before emitting a `FLAG_SILENCE_END` marker and pausing packet transmission.
pub const DEFAULT_HANGOVER_FRAMES: u32 = 15;

/// Decision for a single 10 ms captured PCM frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilenceDecision {
    /// Transmit this encoded Opus audio frame.
    SendAudio,
    /// Transmit a zero-payload `FLAG_SILENCE_END` marker so the receiver transitions cleanly to
    /// silence without running PLC.
    SendSilenceEnd,
    /// Digital silence — do not transmit any UDP packet.
    Suppress,
}

/// Stateful per-stream digital silence detector.
#[derive(Debug, Clone)]
pub struct SilenceDetector {
    threshold: f32,
    hangover_frames: u32,
    active: bool,
    silent_run: u32,
}

impl Default for SilenceDetector {
    fn default() -> Self {
        Self::new(SILENCE_PEAK_THRESHOLD, DEFAULT_HANGOVER_FRAMES)
    }
}

impl SilenceDetector {
    pub fn new(threshold: f32, hangover_frames: u32) -> Self {
        Self {
            threshold,
            hangover_frames,
            active: false,
            silent_run: 0,
        }
    }

    /// Inspect one PCM frame and return whether to send audio, send a silence-end marker, or
    /// suppress transmission.
    pub fn process(&mut self, pcm: &[f32]) -> SilenceDecision {
        let peak = pcm.iter().fold(
            0.0f32,
            |acc, &s| if s.is_finite() { acc.max(s.abs()) } else { acc },
        );

        if peak >= self.threshold {
            self.active = true;
            self.silent_run = 0;
            return SilenceDecision::SendAudio;
        }

        if !self.active {
            return SilenceDecision::Suppress;
        }

        self.silent_run += 1;
        if self.silent_run <= self.hangover_frames {
            SilenceDecision::SendAudio
        } else {
            self.active = false;
            self.silent_run = 0;
            SilenceDecision::SendSilenceEnd
        }
    }

    /// The capture device confirmed an idle hangover without providing PCM.
    pub fn end_idle(&mut self) -> SilenceDecision {
        let active = self.active;
        self.reset();
        if active {
            SilenceDecision::SendSilenceEnd
        } else {
            SilenceDecision::Suppress
        }
    }

    pub fn reset(&mut self) {
        self.active = false;
        self.silent_run = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silence_detector_suppresses_hangs_over_and_resumes_instantly() {
        let mut det = SilenceDetector::new(1e-3, 3);
        let silent = [0.0f32; 64];
        let loud = [0.25f32; 64];

        // Initially silent -> suppressed immediately.
        assert_eq!(det.process(&silent), SilenceDecision::Suppress);
        assert_eq!(det.process(&silent), SilenceDecision::Suppress);

        // First loud frame -> instant resume!
        assert_eq!(det.process(&loud), SilenceDecision::SendAudio);

        // 3 hangover frames still send audio, 4th emits SendSilenceEnd, 5th suppresses.
        assert_eq!(det.process(&silent), SilenceDecision::SendAudio);
        assert_eq!(det.process(&silent), SilenceDecision::SendAudio);
        assert_eq!(det.process(&silent), SilenceDecision::SendAudio);
        assert_eq!(det.process(&silent), SilenceDecision::SendSilenceEnd);
        assert_eq!(det.process(&silent), SilenceDecision::Suppress);

        // Instant resume again!
        assert_eq!(det.process(&loud), SilenceDecision::SendAudio);
    }
}
