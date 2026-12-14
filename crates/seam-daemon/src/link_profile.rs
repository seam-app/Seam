//! Shapes of the weak links that input is measured and tested over.
//!
//! Shared by the relay of `seam-cli bench` and the crossing bench in this crate's tests, so both
//! mean the same thing by a profile name.

use std::time::{Duration, Instant};

/// The link as it looked in one-second samples on 2026-12-10 (a second shape now: the 25 Hz
/// measurement behind [`awdl_ready`] did not show this rhythm): one computer's radio leaves the
/// channel in episodes. From 0.3 s to 3.3 s of every 5.5 s it is away for 60 to 95 ms at a time (once for
/// 250 ms) and back for 55 ms in between. Whatever was sent to or from it meanwhile is delivered
/// together when it returns. Nothing is lost.
pub const BURST_PERIOD_US: u64 = 5_500_000;
pub const BURST_EPISODE_US: std::ops::Range<u64> = 300_000..3_300_000;
pub const BURST_AWAY_US: [u64; 8] = [80_000, 65_000, 90_000, 75_000, 95_000, 60_000, 85_000, 70_000];
pub const BURST_LONG_AWAY: (usize, u64) = (11, 250_000);
pub const BURST_BACK_US: u64 = 55_000;

/// The link measured on hardware on 2026-12-13 (round trips to the gateway 25 times a second for 113 minutes, matched with the
/// system log): while a peer-to-peer Wi-Fi session of the Mac is on (AWDL, switched on by Continuity and AirPlay for 11 to 99 s at
/// a time, minutes apart), its radio leaves the channel twice in every cycle of 0.52 s, for 60 to 100 ms each time. Rarely, for
/// about 3 s, the absences are 200 to 420 ms. Outside a session the link is calm. Nothing is lost, in either direction.
/// This is the primary weak link; `bursts` above came from one-second samples and is kept as a second shape.
pub const AWDL_CYCLE_US: u64 = 520_000;
pub const AWDL_AWAY_US: [u64; 8] = [80_000, 65_000, 100_000, 70_000, 90_000, 60_000, 85_000, 75_000];
pub const AWDL_LONG_AWAY_US: [u64; 3] = [300_000, 200_000, 420_000];

/// When a packet handed to the radio at `at` gets through, on a link that started at `start` and has a session during `session`
/// (microseconds since `start`), with the long absences, one per cycle, in the cycles that start during `long`.
pub fn awdl_ready(
    start: Instant,
    at: Instant,
    session: &std::ops::Range<u64>,
    long: &std::ops::Range<u64>,
) -> Instant {
    let elapsed = at.saturating_duration_since(start).as_micros() as u64;
    if !session.contains(&elapsed) {
        return at;
    }
    let since = elapsed - session.start;
    let (cycle, phase) = ((since / AWDL_CYCLE_US) as usize, since % AWDL_CYCLE_US);
    let cycle_start = elapsed - phase;
    // One instant for the whole absence, so that a relay releases its queue in order.
    let back = |from: u64, away: u64| start + Duration::from_micros((cycle_start + from + away).min(session.end));
    if long.contains(&cycle_start) {
        let away = AWDL_LONG_AWAY_US[cycle % AWDL_LONG_AWAY_US.len()];
        return if phase < away { back(0, away) } else { at };
    }
    for half in 0..2 {
        let from = half as u64 * AWDL_CYCLE_US / 2;
        let away = AWDL_AWAY_US[(cycle * 2 + half) % AWDL_AWAY_US.len()];
        if (from..from + away).contains(&phase) {
            return back(from, away);
        }
    }
    at
}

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

#[cfg(test)]
mod tests {
    use super::*;

    /// The one definition of the measured shape, for every bench that names `awdl`.
    #[test]
    fn awdl_takes_the_radio_away_twice_a_cycle_inside_a_session_and_loses_nothing() {
        let start = Instant::now();
        let session = 1_000_000..14_000_000;
        let long = 5_160_000..8_280_000;
        let ready = |ms: u64, long: &std::ops::Range<u64>| {
            let at = start + Duration::from_millis(ms);
            (awdl_ready(start, at, &session, long) - start).as_millis() as u64
        };
        let plain = |ms| ready(ms, &(0..0));
        // Calm before the session; then away 80 ms, open, away 65 ms half a cycle later, open.
        assert_eq!([plain(0), plain(999), plain(1_000), plain(1_079), plain(1_080)], [0, 999, 1_080, 1_080, 1_080]);
        assert_eq!([plain(1_259), plain(1_260), plain(1_324), plain(1_325), plain(1_519)], [1_259, 1_325, 1_325, 1_325, 1_519]);
        // Calm after it, and an absence never outlasts the session.
        assert_eq!([plain(14_000), plain(20_000)], [14_000, 20_000]);
        assert!((1_000..14_000).all(|ms| plain(ms) <= 14_000));
        // Over the 25 cycles of the session: two absences a cycle, each 60 to 100 ms, and the
        // radio is there about seven tenths of the time. Every packet gets through, in order.
        let absences = |long: &std::ops::Range<u64>| {
            let mut found = Vec::new();
            for ms in 1_000..14_000 {
                assert!(ready(ms, long) >= ms && ready(ms, long) >= ready(ms - 1, long));
                if ready(ms, long) > ms && ready(ms - 1, long) == ms - 1 {
                    found.push(ready(ms, long) - ms);
                }
            }
            found
        };
        let usual = absences(&(0..0));
        assert_eq!(usual.len(), 50);
        assert!(usual.iter().all(|away| (60..=100).contains(away)), "{usual:?}");
        let open = (1_000..14_000).filter(|ms| plain(*ms) == *ms).count();
        assert!((8_900..=9_200).contains(&open), "{open}");
        // The rare stretch: for 3 s each cycle has one absence of 200 to 420 ms instead.
        let with_long = absences(&long);
        let stretch: Vec<u64> = with_long.iter().copied().filter(|away| *away > 100).collect();
        assert_eq!(stretch, [420, 300, 200, 420, 300, 200]);
        assert_eq!(with_long.len(), 50 - 6);
    }
}
