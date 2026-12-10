//! Shapes of the weak links that input is measured and tested over.
//!
//! Shared by the relay of `seam-cli bench` and the crossing bench in this crate's tests, so both
//! mean the same thing by a profile name.

use std::time::{Duration, Instant};

/// The link measured on hardware on 2026-12-10: one computer's radio leaves the channel in
/// episodes. From 0.3 s to 3.3 s of every 5.5 s it is away for 60 to 95 ms at a time (once for
/// 250 ms) and back for 55 ms in between. Whatever was sent to or from it meanwhile is delivered
/// together when it returns. Nothing is lost.
pub const BURST_PERIOD_US: u64 = 5_500_000;
pub const BURST_EPISODE_US: std::ops::Range<u64> = 300_000..3_300_000;
pub const BURST_AWAY_US: [u64; 8] = [80_000, 65_000, 90_000, 75_000, 95_000, 60_000, 85_000, 70_000];
pub const BURST_LONG_AWAY: (usize, u64) = (11, 250_000);
pub const BURST_BACK_US: u64 = 55_000;

/// When a packet handed to the radio at `at` gets through, on a link that started at `start`.
pub fn burst_ready(start: Instant, at: Instant) -> Instant {
    let elapsed = at.saturating_duration_since(start).as_micros() as u64;
    let phase = elapsed % BURST_PERIOD_US;
    if !BURST_EPISODE_US.contains(&phase) {
        return at;
    }
    let mut away_from = BURST_EPISODE_US.start;
    for dwell in 0.. {
        let away = if dwell == BURST_LONG_AWAY.0 {
            BURST_LONG_AWAY.1
        } else {
            BURST_AWAY_US[dwell % BURST_AWAY_US.len()]
        };
        let back = (away_from + away).min(BURST_EPISODE_US.end);
        if phase < back {
            // One instant for the whole dwell, so that the relay releases its queue in order.
            return start + Duration::from_micros(elapsed - phase + back);
        }
        away_from = back + BURST_BACK_US;
        if phase < away_from || away_from >= BURST_EPISODE_US.end {
            break;
        }
    }
    at
}
