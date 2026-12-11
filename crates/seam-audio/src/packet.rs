//! Compact wire framing for real-time Opus audio packets carried over `DatagramLane::Audio`.
//!
//! Wire layout (12-byte little-endian header + Opus payload):
//! ```text
//! [0]      magic_ver   : u8  (0xA1 = Seam Audio v1)
//! [1]      flags       : u8  (bit 0 = SILENCE_END, bit 1 = FEC_ENABLED, bit 2 = TIMING_REPORT)
//! [2..4]   stream_id   : u16 (monotonically bumped when sender restarts capture)
//! [4..8]   seq         : u32 (per-stream 10 ms frame sequence number)
//! [8..12]  timestamp_ms: u32 (first captured sample on the sender monotonic clock, ms)
//! [12..]   opus_data   : [u8] (0 bytes if SILENCE_END, else 1..=MAX_OPUS_PACKET_BYTES)
//! ```

use crate::MAX_OPUS_PACKET_BYTES;

/// Magic + version byte for Seam Audio v1 datagrams.
pub const AUDIO_PACKET_MAGIC: u8 = 0xA1;

/// Fixed audio packet header length in bytes.
pub const AUDIO_HEADER_LEN: usize = 12;

/// Flag bit 0: sender entered digital silence (DTX); receiver should transition cleanly to silence
/// without invoking PLC.
pub const FLAG_SILENCE_END: u8 = 0x01;

/// Flag bit 1: sender has Opus in-band FEC enabled.
pub const FLAG_FEC_ENABLED: u8 = 0x02;

/// Timing feedback. The timestamp slot holds microseconds from capture to encode at the
/// source or the end-to-end estimate at the sink. Older receivers ignore the empty payload.
pub const FLAG_TIMING_REPORT: u8 = 0x04;

/// Decoded Seam Audio datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    pub flags: u8,
    pub stream_id: u16,
    pub seq: u32,
    pub timestamp_ms: u32,
    pub payload: Vec<u8>,
}

impl AudioPacket {
    pub fn timing_report(stream_id: u16, seq: u32, delay_ms: f64) -> [u8; AUDIO_HEADER_LEN] {
        let mut wire = [0; AUDIO_HEADER_LEN];
        Self {
            flags: FLAG_TIMING_REPORT,
            stream_id,
            seq,
            timestamp_ms: (delay_ms * 1000.0).round() as u32,
            payload: Vec::new(),
        }
        .encode_into(&mut wire);
        wire
    }

    #[inline]
    pub fn is_silence_end(&self) -> bool {
        (self.flags & FLAG_SILENCE_END) != 0
    }

    #[inline]
    pub fn has_fec(&self) -> bool {
        (self.flags & FLAG_FEC_ENABLED) != 0
    }

    /// Encode this packet into `out`, returning the total byte length.
    /// Returns `None` if `payload.len() > MAX_OPUS_PACKET_BYTES` or `out` is too small.
    pub fn encode_into(&self, out: &mut [u8]) -> Option<usize> {
        if self.payload.len() > MAX_OPUS_PACKET_BYTES {
            return None;
        }
        let total = AUDIO_HEADER_LEN + self.payload.len();
        if out.len() < total {
            return None;
        }
        out[0] = AUDIO_PACKET_MAGIC;
        out[1] = self.flags;
        out[2..4].copy_from_slice(&self.stream_id.to_le_bytes());
        out[4..8].copy_from_slice(&self.seq.to_le_bytes());
        out[8..12].copy_from_slice(&self.timestamp_ms.to_le_bytes());
        out[AUDIO_HEADER_LEN..total].copy_from_slice(&self.payload);
        Some(total)
    }

    /// Encode this packet into a freshly allocated `Vec<u8>`.
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.payload.len() > MAX_OPUS_PACKET_BYTES {
            return None;
        }
        let mut buf = vec![0u8; AUDIO_HEADER_LEN + self.payload.len()];
        let len = self.encode_into(&mut buf)?;
        buf.truncate(len);
        Some(buf)
    }

    /// Decode a wire datagram into an [`AudioPacket`].
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < AUDIO_HEADER_LEN {
            return None;
        }
        if bytes[0] != AUDIO_PACKET_MAGIC {
            return None;
        }
        let flags = bytes[1];
        let payload_len = bytes.len() - AUDIO_HEADER_LEN;
        if payload_len > MAX_OPUS_PACKET_BYTES {
            return None;
        }
        let is_silence = (flags & FLAG_SILENCE_END) != 0;
        if flags & FLAG_TIMING_REPORT != 0 {
            if flags != FLAG_TIMING_REPORT || payload_len != 0 {
                return None;
            }
        } else if !is_silence && payload_len == 0 {
            return None;
        }
        let stream_id = u16::from_le_bytes(bytes[2..4].try_into().ok()?);
        let seq = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        let timestamp_ms = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        Some(Self {
            flags,
            stream_id,
            seq,
            timestamp_ms,
            payload: bytes[AUDIO_HEADER_LEN..].to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_feedback_uses_only_the_header() {
        let wire = AudioPacket::timing_report(4, 9, 38.917);
        let report = AudioPacket::decode(&wire).unwrap();
        assert_eq!(
            (report.stream_id, report.seq, report.timestamp_ms),
            (4, 9, 38917)
        );
        assert_eq!(report.flags, FLAG_TIMING_REPORT);
        let mut bad = wire.to_vec();
        bad.push(0);
        assert!(AudioPacket::decode(&bad).is_none());
        let mut mixed = wire;
        mixed[1] |= FLAG_SILENCE_END;
        assert!(AudioPacket::decode(&mixed).is_none());
    }

    #[test]
    fn packet_roundtrip_and_validation() {
        let pkt = AudioPacket {
            flags: FLAG_FEC_ENABLED,
            stream_id: 3,
            seq: 12345,
            timestamp_ms: 987654,
            payload: vec![1, 2, 3, 4, 5],
        };
        let encoded = pkt.encode().unwrap();
        assert_eq!(encoded.len(), AUDIO_HEADER_LEN + 5);
        let decoded = AudioPacket::decode(&encoded).unwrap();
        assert_eq!(decoded, pkt);
        assert!(decoded.has_fec());
        assert!(!decoded.is_silence_end());

        // Silence-end marker with empty payload is valid.
        let sil = AudioPacket {
            flags: FLAG_SILENCE_END,
            stream_id: 3,
            seq: 12346,
            timestamp_ms: 987664,
            payload: Vec::new(),
        };
        let enc_sil = sil.encode().unwrap();
        let dec_sil = AudioPacket::decode(&enc_sil).unwrap();
        assert!(dec_sil.is_silence_end());
        assert!(dec_sil.payload.is_empty());

        // Non-silence empty payload is rejected.
        let mut bad = enc_sil.clone();
        bad[1] = 0;
        assert!(AudioPacket::decode(&bad).is_none());

        // Wrong magic rejected.
        let mut bad_magic = encoded.clone();
        bad_magic[0] = 0xFF;
        assert!(AudioPacket::decode(&bad_magic).is_none());
    }
}
