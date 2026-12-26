//! Local, per-connection indication of sustained fallback. Transport choice stays in seam-net.
use super::SharedEngine;
use crate::types::{EngineEvent, SlowChannel, SlowDirection};
use seam_net::PeerLinkTelemetrySnapshot;

const SHOW_AFTER_US: i64 = 5_000_000;
const CLEAR_AFTER_US: i64 = 3_000_000;

/// Each direction has its own monotonic clock. Retain the first wall time through brief recoveries.
fn next(current: Option<u64>, code: u8, age_us: i64, now_ms: u64) -> Option<u64> {
    match code {
        2 if current.is_none() && age_us >= SHOW_AFTER_US => {
            Some(now_ms.saturating_sub(age_us as u64 / 1_000))
        }
        1 if age_us >= CLEAR_AFTER_US => None,
        _ => current,
    }
}

#[derive(Default)]
pub(super) struct Episodes {
    outgoing: Option<u64>,
    incoming: Option<u64>,
    published: Option<SlowChannel>,
}

impl Episodes {
    fn tick(&mut self, sample: &PeerLinkTelemetrySnapshot, now_ms: u64) -> bool {
        let g = &sample.gauges;
        self.outgoing = next(self.outgoing, sample.transport, g.transport_age_us, now_ms);
        // An unanswered write alone tells us nothing about a sleeping peer.
        // Require a Ping or matched Pong in this window to start the estimate.
        if self.incoming.is_some()
            || g.rx_ping_yes_n > 0
            || g.rx_ping_no_n > 0
            || sample.rtt_samples > 0
        {
            self.incoming = next(
                self.incoming,
                g.peer_udp_report as u8,
                g.peer_udp_report_age_us,
                now_ms,
            );
        }
        let shown = self.visible(sample.transport == 2);
        let changed = shown != self.published;
        self.published = shown;
        changed
    }

    // A snapshot may see a new transport between ticks. Use its own link for the label.
    pub(super) fn snapshot(&self, link: Option<&seam_net::PeerLinkQuality>) -> Option<SlowChannel> {
        self.visible(link.is_some_and(|l| l.transport == "tcp-fallback"))
    }

    fn visible(&self, tcp: bool) -> Option<SlowChannel> {
        let since_ms = self.outgoing.into_iter().chain(self.incoming).min()?;
        let direction = match (tcp, self.incoming.is_some()) {
            (true, true) => Some(SlowDirection::Both),
            (true, false) => Some(SlowDirection::Out),
            (false, true) => Some(SlowDirection::In),
            (false, false) => None,
        };
        Some(SlowChannel { since_ms, direction })
    }
}

/// The next tick can retry a busy state lock without losing elapsed time.
/// PeerConnected replaces the record and PeerDisconnected clears it immediately.
pub(super) fn update(shared: &SharedEngine, samples: &[PeerLinkTelemetrySnapshot], now_ms: u64) {
    if samples.is_empty() {
        return;
    }
    let Ok(mut state) = shared.state.try_lock() else { return };
    let mut changed = false;
    for sample in samples {
        let Some(peer) = state.peers.get_mut(&sample.host_id) else { continue };
        if !peer.online || peer.sender.as_ref().map(super::PeerHandle::conn_id) != Some(sample.conn_id) {
            continue;
        }
        changed |= peer.slow_channel.tick(sample, now_ms);
    }
    drop(state);
    if changed {
        let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Engine, EngineStartOptions, HostId, HostInfo, Os, PeerSnapshot};
    use serde_json::json;

    fn sample(transport: u8, age_ms: i64, report: i64, report_ms: i64) -> PeerLinkTelemetrySnapshot {
        PeerLinkTelemetrySnapshot {
            transport,
            gauges: seam_net::gauges::Sample {
                transport_age_us: age_ms * 1_000,
                peer_udp_report: report,
                peer_udp_report_age_us: report_ms * 1_000,
                rx_ping_yes_n: 1,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn check(episodes: &Episodes, transport: &str, expected: serde_json::Value) {
        let link = seam_net::PeerLinkQuality {
            rtt_ms: None, jitter_ms: None, loss_pct: 0.0, transport: transport.to_owned(),
        };
        let value = serde_json::to_value(episodes.snapshot(Some(&link))).unwrap();
        assert_eq!(value, expected);
        if !value.is_null() {
            let out = matches!(value["direction"].as_str(), Some("out" | "both"));
            assert_eq!(out, link.transport == "tcp-fallback");
        }
    }

    #[test]
    fn outgoing_recovery_is_neutral_then_either_reappears_or_clears() {
        let mut e = Episodes::default();
        assert!(e.tick(&sample(2, 5000, 1, 7000), 10_000));
        check(&e, "tcp-fallback", json!({"sinceMs":5000,"direction":"out"}));
        // Snapshot reads can see a transition before the next reporting tick.
        check(&e, "udp", json!({"sinceMs":5000}));
        check(&e, "connecting", json!({"sinceMs":5000}));
        assert!(e.tick(&sample(1, 1000, 1, 9000), 12_000));
        assert!(!e.tick(&sample(1, 2000, 1, 10000), 13_000));
        assert!(e.tick(&sample(2, 50, 1, 11000), 14_000));
        check(&e, "tcp-fallback", json!({"sinceMs":5000,"direction":"out"}));
        assert!(e.tick(&sample(1, 3000, 1, 15000), 18_000));
        check(&e, "udp", json!(null));
        let old: SlowChannel = serde_json::from_value(json!({"sinceMs":999})).unwrap();
        assert_eq!(serde_json::to_value(old).unwrap(), json!({"sinceMs":999}));
    }

    #[test]
    fn earlier_start_moves_when_the_older_of_two_independent_episodes_ends() {
        let mut e = Episodes::default();
        assert!(e.tick(&sample(2, 5000, 2, 4999), 10_000));
        check(&e, "tcp-fallback", json!({"sinceMs":5000,"direction":"out"}));
        assert!(e.tick(&sample(2, 6000, 2, 5999), 11_000));
        check(&e, "tcp-fallback", json!({"sinceMs":5000,"direction":"both"}));
        assert!(e.tick(&sample(1, 10, 2, 6999), 12_000));
        check(&e, "udp", json!({"sinceMs":5000,"direction":"in"}));
        assert!(e.tick(&sample(1, 3000, 2, 9989), 14_990));
        check(&e, "udp", json!({"sinceMs":5001,"direction":"in"}));
        assert!(e.tick(&sample(2, 1, 1, 1000), 16_000));
        check(&e, "tcp-fallback", json!({"sinceMs":5001,"direction":"both"}));
        assert!(e.tick(&sample(2, 2001, 1, 3000), 18_000));
        check(&e, "tcp-fallback", json!(null));
    }

    #[test]
    fn a_quiet_or_starting_peer_does_not_appear_and_incoming_can_clear_first() {
        let mut e = Episodes::default();
        assert!(!e.tick(&sample(0, 2000, 2, 0), 2_000));
        assert!(!e.tick(&sample(1, 1000, 1, 1000), 3_000));
        let mut silent = sample(1, 9000, 2, 5000);
        silent.gauges.rx_ping_yes_n = 0;
        assert!(!e.tick(&silent, 11_000));
        silent.gauges.rx_pong_no_n = 1;
        silent.gauges.pong_rejected_n = 1;
        assert!(!e.tick(&silent, 11_500));
        silent.rtt_samples = 1;
        silent.gauges.peer_udp_report_age_us = 6_000_000;
        assert!(e.tick(&silent, 12_000));
        check(&e, "udp", json!({"sinceMs":6000,"direction":"in"}));
        assert!(e.tick(&sample(2, 5000, 2, 12000), 18_000));
        assert!(!e.tick(&sample(2, 7000, 1, 1999), 20_000));
        assert!(!e.tick(&sample(2, 8000, 2, 300), 21_000));
        assert!(e.tick(&sample(2, 12000, 1, 3000), 25_000));
        check(&e, "tcp-fallback", json!({"sinceMs":13000,"direction":"out"}));
    }

    #[test]
    fn boundaries_use_the_current_uninterrupted_transport_age() {
        assert_eq!(next(None, 0, 10_000_000, 20_000), None);
        assert_eq!(next(None, 2, -1, 20_000), None);
        assert_eq!(next(None, 2, 4_999_999, 20_000), None);
        // A brief change between observations restarts the transport clock.
        assert_eq!(next(None, 2, 200_000, 21_000), None);
        let shown = Some(20_800);
        assert_eq!(next(None, 2, 5_000_000, 25_800), shown);
        assert_eq!(next(None, 2, 5_701_000, 26_501), shown);
        assert_eq!(next(shown, 1, 2_999_999, 30_000), shown);
        assert_eq!(next(shown, 1, 3_000_000, 30_000), None);
    }

    #[test]
    fn brief_recovery_and_connecting_preserve_the_episode_even_across_a_clock_change() {
        let shown = Some(4_500);
        let mut state = next(None, 2, 5_500_000, 10_000);
        for (transport, age, now) in [
            (1, 2_500_000, 13_000), (0, 8_000_000, 21_000),
            (2, 100_000, 21_100), (2, 6_000_000, 1_000),
        ] {
            state = next(state, transport, age, now);
            assert_eq!(state, shown);
        }
        assert_eq!(next(state, 1, 3_000_001, 4_200), None);
    }

    #[test]
    fn publishes_only_edges_per_live_connection_without_tips_or_logging() {
        let dir = std::env::temp_dir().join(format!("seam-slow-{}", HostId::new_v4()));
        let (_, backend) = crate::mock::MockPlatform::with_os(Os::Windows, vec![]);
        let engine = Engine::start_with_backend(dir.clone(), backend, EngineStartOptions::default()).unwrap();
        let shared = &engine.shared;
        shared.link_log.shutdown();
        shared.state.lock().unwrap().config.options.connection_tips = false;
        let connect = |id, conn| {
            let (sender, far) = super::super::PeerHandle::unconnected(id, conn, Os::Windows);
            let host = HostInfo { id, name: "Mock".into(), os: Os::Windows, displays: vec![] };
            super::super::handle_peer_connected(shared, host, ([127, 0, 0, 1], 1).into(), [0; 32], sender);
            far
        };
        let a = HostId::from_u128(1);
        let b = HostId::from_u128(2);
        let (_a, _b) = (connect(a, 1), connect(b, 2));
        let peer = |id| {
            let p = engine.snapshot().peers.into_iter().find(|p| p.id == id).unwrap();
            let value = serde_json::to_value(&p).unwrap();
            assert_eq!(serde_json::from_value::<PeerSnapshot>(value.clone()).unwrap(), p);
            value
        };
        let sample = |host_id, conn_id, transport, age| PeerLinkTelemetrySnapshot {
            host_id, conn_id, transport,
            gauges: seam_net::gauges::Sample { transport_age_us: age, ..Default::default() },
            ..Default::default()
        };
        let mut events = engine.subscribe();
        let slow = sample(a, 1, 2, 5_400_000);
        let other = sample(b, 2, 2, 1_000_000);
        update(shared, &[slow, other], 12_000);
        assert_eq!(peer(a)["slowChannel"], json!({"sinceMs":6600}));
        assert!(peer(b).get("slowChannel").is_none());
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SnapshotChanged)));
        update(shared, &[sample(a, 1, 2, 6_400_000), other], 13_000);
        assert!(matches!(events.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)));
        let recovering = sample(a, 1, 1, 1_000_000);
        update(shared, &[recovering, other], 14_000);
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SnapshotChanged)));
        update(shared, &[recovering, other], 15_000);
        assert!(matches!(events.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)));
        update(shared, &[sample(a, 1, 1, 3_000_000), other], 16_000);
        assert!(peer(a).get("slowChannel").is_none());
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SnapshotChanged)));

        let mut incoming = sample(a, 1, 0, 0);
        incoming.gauges.peer_udp_report = 2;
        incoming.gauges.peer_udp_report_age_us = 5_000_000;
        incoming.gauges.rx_ping_yes_n = 1;
        update(shared, &[incoming, other], 21_000);
        let snapshot = peer(a);
        assert_eq!(snapshot["link"]["transport"], "connecting");
        assert_eq!(snapshot["slowChannel"], json!({"sinceMs":16000,"direction":"in"}));
        assert!(matches!(events.try_recv(), Ok(EngineEvent::SnapshotChanged)));
        update(shared, &[slow, sample(b, 2, 2, 6_000_000)], 22_000);
        let _replacement = connect(a, 3);
        assert!(peer(a).get("slowChannel").is_none());
        update(shared, &[slow], 23_000);
        assert!(peer(a).get("slowChannel").is_none());
        assert_eq!(peer(b)["slowChannel"], json!({"sinceMs":16000}));
        super::super::handle_peer_disconnected(shared, b, 2, "mock".into(), false);
        assert!(peer(b).get("slowChannel").is_none());
        super::super::handle_peer_disconnected(shared, a, 3, "mock".into(), false);
        engine.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
    }
}
