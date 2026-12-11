use super::{PacketLossTracker, RttJitterTracker};
use std::time::Duration;

#[derive(Clone, Copy, Debug)]
enum Profile {
    Clean,
    W1,
    W2,
    W3,
}

// SplitMix64's finalizer supplies repeatable independent delay and loss phases.
fn draw(seed: u64, index: u64) -> u64 {
    let x = seed.wrapping_add(index.wrapping_mul(0x9e3779b97f4a7c15));
    let x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    let x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

impl Profile {
    fn delay_us(self, seed: u64, index: u64) -> u64 {
        let noise = draw(seed, index);
        match self {
            Self::Clean => 2_000,
            Self::W1 => 2_000 + noise % 10_001,
            Self::W2 => {
                let phase = (index + seed % 173) % 173;
                2_000
                    + if phase < 32 { noise % 30_001 } else { 0 }
                    + if phase == 31 { 100_000 } else { 0 }
            }
            Self::W3 => 20_000 + if noise.is_multiple_of(8) { 24_000 } else { 0 },
        }
    }

    fn dropped(self, seed: u64, index: u64) -> bool {
        let block_size = match self {
            Self::Clean => return false,
            Self::W1 => 200,
            Self::W2 => 50,
            Self::W3 => 80,
        };
        let block = index / block_size;
        let width = match self {
            Self::W3 => 3 + (block + seed) % 3,
            _ => 1,
        };
        let start = draw(seed, block) % (block_size - width + 1);
        (start..start + width).contains(&(index % block_size))
    }
}

#[test]
fn first_packet_starts_five_second_loss_window() {
    let mut tracker = PacketLossTracker::new();
    let first = tracker.window_start + Duration::from_secs(6);
    tracker.record(1, first);
    tracker.record(3, first + Duration::from_secs(1));
    assert_eq!(tracker.loss_pct(), 33.33);
    tracker.record(5, first + Duration::from_secs(5));
    assert_eq!(tracker.loss_pct(), 50.0);
}

// Receiver setup precedes traffic by 2.7 s. Compare its percentage at 250 ms
// snapshots with the known drops in the sequence range of each observed 5 s
// interval. In-flight/reordered packets can still look temporarily lost.
fn loss_error(profile: Profile, seed: u64) -> f64 {
    let mut tracker = PacketLossTracker::new();
    let origin = tracker.window_start + Duration::from_millis(2700);
    let mut arrivals: Vec<_> = (0..6000)
        .filter(|&i| !profile.dropped(seed, i))
        .map(|i| (i * 4_000 + profile.delay_us(seed, i), i + 1))
        .collect();
    arrivals.sort_unstable();
    let (mut start_us, mut first_seq) = arrivals[0];
    let mut max_seq = first_seq;
    let mut next_snapshot = start_us + 250_000;
    let ground_truth = |first, last| {
        let dropped = (first..=last)
            .filter(|&s| profile.dropped(seed, s - 1))
            .count();
        100.0 * dropped as f64 / (last - first + 1) as f64
    };
    let mut previous_truth = 0.0;
    let mut errors = Vec::new();
    for (time_us, seq) in arrivals {
        while next_snapshot < time_us {
            let truth = if max_seq >= first_seq {
                ground_truth(first_seq, max_seq)
            } else {
                previous_truth
            };
            errors.push((tracker.loss_pct() - truth).abs());
            next_snapshot += 250_000;
        }
        if time_us - start_us >= 5_000_000 {
            previous_truth = ground_truth(first_seq, max_seq);
            first_seq = max_seq + 1;
            start_us = time_us;
        }
        max_seq = max_seq.max(seq);
        tracker.record(seq, origin + Duration::from_micros(time_us));
    }
    errors.iter().sum::<f64>() / errors.len() as f64
}

// Mock successful probes at the default 250 ms cadence. RTT/2 and the
// rounded 0.3 RTT EWMA model the UI estimate, before display formatting.
fn probe_errors(profile: Profile, seed: u64) -> (f64, f64, f64) {
    let mut tracker = RttJitterTracker::default();
    let mut deltas = Vec::new();
    let mut previous = None;
    let mut smoothed = None;
    let mut max_jitter_error = 0.0_f64;
    let mut rtt_error = 0.0;
    let mut one_way_error = 0.0;
    for i in 0..192 {
        let index = i * 250 / 4;
        let forward = profile.delay_us(seed, index) as f64;
        let reverse = profile.delay_us(seed ^ 0x314159, index) as f64;
        let rtt = forward + reverse;
        tracker.record_rtt_us(rtt as u64);
        if let Some(prev) = previous {
            let delta: f64 = rtt - prev;
            deltas.push(delta.abs());
            // Closed form for the estimator initialized at its first delta.
            let decay = 15.0_f64 / 16.0;
            let mut reference = deltas[0] * decay.powi(deltas.len() as i32 - 1);
            for (k, value) in deltas.iter().rev().take(deltas.len() - 1).enumerate() {
                reference += value / 16.0 * decay.powi(k as i32);
            }
            let observed = tracker.jitter_ms().unwrap();
            max_jitter_error = max_jitter_error.max((observed - reference / 1000.0).abs());
        } else {
            assert_eq!(tracker.jitter_ms(), None);
        }
        previous = Some(rtt);
        let ewma = smoothed.map_or(rtt, |prior: f64| (0.3 * rtt + 0.7 * prior).round());
        smoothed = Some(ewma);
        let reported_rtt_ms = (ewma / 100.0).round() / 10.0;
        rtt_error += (reported_rtt_ms - rtt / 1000.0).abs();
        one_way_error += (reported_rtt_ms / 2.0 - forward / 1000.0).abs();
    }
    (max_jitter_error, rtt_error / 192.0, one_way_error / 192.0)
}

#[test]
fn weak_link_reporting_profiles() {
    for profile in [Profile::Clean, Profile::W1, Profile::W2, Profile::W3] {
        for seed in [17, 53, 101] {
            let loss = loss_error(profile, seed);
            let (jitter, rtt, one_way) = probe_errors(profile, seed);
            println!("{profile:?} seed={seed} loss_mae_pp={loss:.4} jitter_max_ms={jitter:.4} rtt_mae_ms={rtt:.4} one_way_mae_ms={one_way:.4}");
            assert!(jitter <= 0.050_001);
            assert!(loss < 0.20, "{profile:?} seed={seed} loss MAE {loss}");
            if matches!(profile, Profile::Clean) {
                assert_eq!((loss, jitter, rtt, one_way), (0.0, 0.0, 0.0, 0.0));
            }
        }
    }
}

#[test]
fn peer_link_metrics_tracks_rtt_window_and_resets_peaks() {
    use super::PeerLinkPeaks;

    let metrics = super::PeerLinkMetrics::new();
    assert_eq!(metrics.take_rtt_window(), (0, 0, 0, 0));
    assert_eq!(metrics.take_peaks(), PeerLinkPeaks::default());

    metrics.record_rtt_us(2_000);
    metrics.record_rtt_us(500);
    metrics.record_rtt_us(4_500);
    assert_eq!(metrics.take_rtt_window(), (3, 500, 7_000, 4_500));
    assert_eq!(metrics.take_rtt_window(), (0, 0, 0, 0));

    metrics.record_tcp_tx(120);
    metrics.record_tcp_tx(80);
    metrics.record_tcp_rx();
    metrics.record_tx_drop();
    metrics.record_motion_gap_us(3_000);
    metrics.record_motion_gap_us(9_500);
    metrics.record_motion_gap_us(4_000);
    // The peer's connection clock may be ahead of ours, so offsets can be negative.
    metrics.record_keepalive_offset_us(-1_200);
    metrics.record_keepalive_offset_us(85_000);
    metrics.record_keepalive_offset_us(300);
    metrics.record_net_wake_late_us(15_600);
    metrics.record_udp_queue_wait_us(750);
    metrics.record_udp_queue_wait_us(12_400);
    metrics.record_tcp_queue_wait_us(40);
    metrics.record_tcp_write_us(3_100);
    metrics.record_tcp_write_us(90);

    assert_eq!(metrics.tcp_counters(), (2, 1, 200));
    assert_eq!(metrics.tx_drops_total(), 1);
    assert_eq!(
        metrics.take_peaks(),
        PeerLinkPeaks {
            motion_gap_max_us: 9_500,
            keepalive_samples: 3,
            keepalive_offset_min_us: -1_200,
            keepalive_offset_max_us: 85_000,
            net_wake_late_max_us: 15_600,
            udp_queue_max_us: 12_400,
            tcp_queue_max_us: 40,
            tcp_write_max_us: 3_100,
        }
    );
    // Peaks cover one interval only; totals stay.
    assert_eq!(metrics.take_peaks(), PeerLinkPeaks::default());
    assert_eq!(metrics.tx_drops_total(), 1);
}
