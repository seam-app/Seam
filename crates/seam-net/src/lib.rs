//! Networking, mDNS discovery, encrypted Noise `XXpsk3` TCP transport, encrypted UDP motion
//! channel with 1024-packet replay window, 100 ms keepalives, and peer mesh for Seam.

pub mod bulk;
pub mod datagram;
pub mod discovery;
pub mod error;
#[cfg(feature = "input-bench")]
pub mod input_trace;
pub mod membership;
#[cfg(any(test, feature = "test-links"))]
pub mod motion_gate;
pub mod multipath;
pub mod node;
pub mod path;
pub mod priority;
pub mod qos;
pub mod secret;
pub mod gauges;
pub mod stats;
pub mod transport;
pub mod udp;

pub use bulk::{
    set_current_thread_low_priority, sweep_stale_incoming_dirs, BulkDecision, BulkFileEntry,
    BulkFileReceiver, BulkFinalAck, BulkHandler, BulkNode, BulkNoiseAuth, BulkPayloadHeader,
    BulkTransferHeader, OutboundFileSource, OutboundFileSpec, OutboundProgressFn, BULK_CHUNK_SIZE,
    BULK_MIN_SUSTAINED_BYTES_PER_SEC, BULK_TRANSFER_BASE_GRACE, DEFAULT_INPUT_ACTIVE_BULK_CAP_BPS,
    MAX_BULK_FILES_PER_TRANSFER, MAX_INLINE_BULK_BYTES,
};
pub use datagram::{DatagramHandler, DatagramLane, MAX_DATAGRAM_PAYLOAD, MAX_DATAGRAM_WIRE};
pub use discovery::{
    addr_preference_rank, sort_preferred_addrs, DiscoveredPeer, JoinDiscoveryHandle,
    MDNS_SERVICE_TYPE,
};
pub use error::NetError;
pub use membership::{
    compute_space_id_tag_hex, create_initial_space_state, decode_hex_32, encode_hex,
    generate_member_psk, join_space_discover_and_dial, join_space_with_candidates, sanitize_name,
    set_dir_restricted,
    sign_space_state, space_state_admit_member, space_state_has_member, space_state_member_by_key,
    space_state_remove_member, space_state_set_allow_joins, space_state_set_has_password,
    try_join_addr, verify_ed25519, verify_space_state, verify_space_state_self,
    write_file_restricted, IpBackoffConfig, IpBackoffTracker, JoinAccepted, JoinError,
    NodeIdentity, SpaceMembership, DEFAULT_IP_BACKOFF_BASE, DEFAULT_IP_BACKOFF_MAX,
    DEFAULT_IP_BACKOFF_THRESHOLD, DEFAULT_IP_BACKOFF_WINDOW, DEFAULT_JOIN_DISCOVERY_TIMEOUT,
    JOIN_REPLY_FULL, JOIN_REPLY_REMOVED, MAX_NAME_LEN, MAX_SPACE_MEMBERS,
};
#[cfg(feature = "test-links")]
pub use node::UnconnectedPeer;
pub use node::{
    is_high_priority, is_input_message, NetConfig, NetEvent, NetInputEvent, NetNode, PeerHandle,
    DEFAULT_PEER_TIMEOUT, DEFAULT_PING_INTERVAL, INBOUND_WRONG_CODE_COOLDOWN,
    MAX_CONCURRENT_INBOUND_HANDSHAKES, MAX_INBOUND_HANDSHAKES_PER_IP,
};
pub use priority::set_current_thread_high_priority;
pub use qos::{
    awdl_tx_packets, collect_network_hints, detect_awdl_active, detect_network_hints, dscp_to_tos,
    set_sock_ref_dscp, set_socket_dscp, set_socket_service_type, ServiceType, DSCP_AF41, DSCP_CS1,
    DSCP_EF,
};
pub use secret::{
    compute_code_tag_hex, generate_join_code, legacy_code_tag_hex, normalize_join_code, SpaceSecret, JOIN_CODE_CHARS,
};
pub use stats::{
    delay_clock_us, BenchReport, DelaySample, DelaySamples, LatencySummary, LinkTelemetry, MotionJitterTracker,
    MotionStatsSnapshot, PeerLinkQuality, PeerLinkTelemetrySnapshot, PeerNetDiagnostics, RingRecorder,
};
pub use transport::{
    CONN_MODE_JOIN, CONN_MODE_MEMBER, DEFAULT_PORT, HANDSHAKE_TIMEOUT, MAX_NOISE_MESSAGE,
    MAX_NOISE_PLAINTEXT, NOISE_PATTERN,
};
pub use multipath::MultipathConfig;
pub use udp::{
    ReplayWindow, UdpFaultConfig, DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL,
    MAX_AUDIO_DATAGRAM_PAYLOAD, MAX_UDP_PACKET, REPLAY_WINDOW_SIZE,
};

#[cfg(test)]
mod tests {
    // The file sits in `src/tests/` because a `#[path]` through a folder that does not exist ("../x.rs" from this
    // inline module) only resolves on Windows.
    #[path = "multipath_tests.rs"]
    mod multipath_net;

    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use seam_proto::{
        Button, DisplayInfo, HostInfo, Layout, Message, MomentumPhase, Motion, Os, Placement,
        PointerDevice, ScrollEvent, ScrollPhase,
    };
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use uuid::Uuid;

    use super::*;

    pub(crate) fn test_host(n: u128, name: &str, os: Os) -> HostInfo {
        HostInfo {
            id: Uuid::from_u128(n),
            name: name.to_string(),
            os,
            displays: vec![DisplayInfo {
                id: 1,
                name: "Primary".to_string(),
                local_x: 0,
                local_y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                primary: true,
            }],
        }
    }

    pub(crate) fn loopback_config(
        host: HostInfo,
        identity: NodeIdentity,
        membership: SpaceMembership,
    ) -> NetConfig {
        NetConfig {
            host,
            identity,
            membership,
            port: 0,
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            enable_mdns: false,
            ping_interval: DEFAULT_PING_INTERVAL,
            peer_timeout: DEFAULT_PEER_TIMEOUT,
            udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
            udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
            udp_fault: UdpFaultConfig::default(),
            ip_backoff: IpBackoffConfig::default(),
        }
    }

    /// Build a ready-to-connect owner + member pair sharing the same signed `SpaceState` and
    /// `member_psk` (for transport/UDP/heartbeat unit tests).
    fn test_pair_memberships(
        host_a: &HostInfo,
        id_a: &NodeIdentity,
        host_b: &HostInfo,
        id_b: &NodeIdentity,
        secret: &SpaceSecret,
    ) -> (SpaceMembership, SpaceMembership) {
        let member_psk = generate_member_psk();
        let st1 = create_initial_space_state(host_a, "TestSpace".into(), secret.has_password(), id_a);
        let st2 = space_state_admit_member(&st1, host_b, *id_b.noise_public(), id_a).unwrap();
        let mem_a = SpaceMembership {
            space_state: st2.clone(),
            member_psk,
            join_psk: Some(*secret.psk()),
            join_code_tag_hex: Some(secret.code_tag_hex()),
            is_owner: true,
        };
        let mem_b = SpaceMembership {
            space_state: st2,
            member_psk,
            join_psk: Some(*secret.psk()),
            join_code_tag_hex: Some(secret.code_tag_hex()),
            is_owner: false,
        };
        (mem_a, mem_b)
    }

    pub(crate) fn test_solo_owner_membership(
        host: &HostInfo,
        id: &NodeIdentity,
        secret: &SpaceSecret,
    ) -> SpaceMembership {
        let st = create_initial_space_state(host, "SoloSpace".into(), secret.has_password(), id);
        SpaceMembership {
            space_state: st,
            member_psk: generate_member_psk(),
            join_psk: Some(*secret.psk()),
            join_code_tag_hex: Some(secret.code_tag_hex()),
            is_owner: true,
        }
    }

    async fn wait_for_peer_connected(
        rx: &mut tokio::sync::mpsc::Receiver<NetEvent>,
    ) -> (HostInfo, PeerHandle) {
        timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                if let NetEvent::PeerConnected { host, sender, .. } = ev {
                    return (host, sender);
                }
            }
            panic!("event channel closed before PeerConnected");
        })
        .await
        .expect("timed out waiting for PeerConnected")
    }

    #[tokio::test]
    async fn loopback_handshake_ordered_roundtrip_and_udp_keepalive() {
        let secret = SpaceSecret::from_code("TEST1-CODE2").unwrap();
        let host_a = test_host(1, "HostA", Os::Windows);
        let host_b = test_host(2, "HostB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();

        // UDP shares the exact same port number as TCP.
        assert_eq!(node_a.local_addr().port(), node_a.udp_local_addr().port());
        assert_eq!(node_b.local_addr().port(), node_b.udp_local_addr().port());

        node_a.connect_manual(node_b.local_addr());

        let (seen_b, sender_to_b) = wait_for_peer_connected(&mut rx_a).await;
        let (seen_a, sender_to_a) = wait_for_peer_connected(&mut rx_b).await;
        assert_eq!(seen_b.id, host_b.id);
        assert_eq!(seen_a.id, host_a.id);

        // Initial UDP keepalives confirm bidirectional UDP reachability within milliseconds.
        let deadline = Instant::now() + Duration::from_secs(2);
        while (!sender_to_b.is_udp_active() || !sender_to_a.is_udp_active())
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sender_to_b.is_udp_active(), "expected UDP active A->B");
        assert!(sender_to_a.is_udp_active(), "expected UDP active B->A");

        // Send Protocol v3 messages over TCP and verify FIFO ordering.
        let sent_hi = vec![
            Message::FocusGrant {
                driver: host_a.id,
                epoch: 2,
                to: host_b.id,
                display_id: 1,
                x: 10.0,
                y: 20.0,
            },
            Message::MouseButton {
                epoch: 2,
                motion_seq: 1,
                cum_dx: 5.5,
                cum_dy: -2.25,
                button: Button::Left,
                down: true,
                hops: 0,
            },
            Message::Scroll {
                epoch: 2,
                motion_seq: 1,
                cum_dx: 5.5,
                cum_dy: -2.25,
                ev: ScrollEvent {
                    dx: 0.0,
                    dy: -120.0,
                    precise: false,
                    device: PointerDevice::Mouse,
                    phase: ScrollPhase::None,
                    momentum: MomentumPhase::None,
                },
                hops: 0,
            },
            Message::Key {
                epoch: 2,
                motion_seq: 1,
                cum_dx: 5.5,
                cum_dy: -2.25,
                usage: 0x04,
                down: true,
                hops: 0,
            },
            Message::Key {
                epoch: 2,
                motion_seq: 1,
                cum_dx: 5.5,
                cum_dy: -2.25,
                usage: 0x04,
                down: false,
                hops: 0,
            },
            Message::ReleaseAll,
        ];

        for msg in &sent_hi {
            sender_to_b.send(msg.clone()).unwrap();
        }

        for expected in &sent_hi {
            let got = timeout(Duration::from_secs(3), async {
                while let Some(ev) = rx_b.recv().await {
                    if let NetEvent::Message { from, message } = ev {
                        assert_eq!(from, host_a.id);
                        return message;
                    }
                }
                panic!("rx_b closed");
            })
            .await
            .expect("timed out waiting for message");
            assert_eq!(&got, expected);
        }

        // Send a UDP Motion datagram and verify delivery on B.
        let sample_motion = Motion {
            epoch: 2,
            seq: 1,
            cum_dx: 42.5,
            cum_dy: -18.25,
        };
        sender_to_b.send_motion(sample_motion).unwrap();
        let got_motion = timeout(Duration::from_secs(3), async {
            while let Some(ev) = rx_b.recv().await {
                if let NetEvent::Message {
                    from,
                    message: Message::Motion(m),
                } = ev
                {
                    assert_eq!(from, host_a.id);
                    return m;
                }
            }
            panic!("rx_b closed");
        })
        .await
        .expect("timed out waiting for UDP Motion");
        assert_eq!(got_motion, sample_motion);

        // Verify a large message near MAX_FRAME_SIZE round-trips cleanly across chunked Noise frames.
        let large_clip = Message::Clipboard {
            text: "A".repeat(65_520),
        };
        sender_to_a.send(large_clip.clone()).unwrap();
        let got_large = timeout(Duration::from_secs(3), async {
            while let Some(ev) = rx_a.recv().await {
                if let NetEvent::Message { from, message } = ev {
                    assert_eq!(from, host_b.id);
                    return message;
                }
            }
            panic!("rx_a closed");
        })
        .await
        .expect("timed out waiting for large frame");
        assert_eq!(got_large, large_clip);

        // Wait briefly for at least one Pong to populate EWMA latency.
        tokio::time::sleep(Duration::from_millis(300)).await;
        let lat = node_a.peer_latency_ms(host_b.id);
        assert!(lat.is_some(), "expected EWMA latency after heartbeat");
        assert!(lat.unwrap() < 100.0, "unexpectedly high loopback RTT: {lat:?}");

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn wrong_space_code_is_rejected() {
        let secret_a = SpaceSecret::from_code("AAAAA-BBBBB").unwrap();
        let secret_b = SpaceSecret::from_code("CCCCC-DDDDD").unwrap();
        let host_a = test_host(10, "HostA", Os::Windows);
        let host_b = test_host(20, "HostB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let mem_a = test_solo_owner_membership(&host_a, &id_a, &secret_a);
        let mem_b = test_solo_owner_membership(&host_b, &id_b, &secret_b);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a, id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b, id_b, mem_b))
            .await
            .unwrap();

        node_a.connect_manual(node_b.local_addr());

        let err_a = timeout(Duration::from_secs(3), async {
            while let Some(ev) = rx_a.recv().await {
                match ev {
                    NetEvent::PeerConnected { .. } => {
                        panic!("wrong space code must not connect!");
                    }
                    NetEvent::DialError { error, .. } => return error,
                    _ => {}
                }
            }
            panic!("rx_a closed");
        })
        .await
        .expect("timed out waiting for DialError on initiator");

        let err_b = timeout(Duration::from_secs(3), async {
            while let Some(ev) = rx_b.recv().await {
                match ev {
                    NetEvent::PeerConnected { .. } => {
                        panic!("wrong space code must not connect!");
                    }
                    NetEvent::DialError { error, .. } => return error,
                    _ => {}
                }
            }
            panic!("rx_b closed");
        })
        .await
        .expect("timed out waiting for DialError on responder");

        assert!(
            err_a.to_lowercase().contains("handshake")
                || err_a.to_lowercase().contains("code")
                || err_a.to_lowercase().contains("password"),
            "expected clear handshake error on initiator, got: {err_a}"
        );
        assert!(
            err_b.to_lowercase().contains("authentication")
                || err_b.to_lowercase().contains("code")
                || err_b.to_lowercase().contains("password")
                || err_b.to_lowercase().contains("handshake"),
            "expected clear handshake error on responder, got: {err_b}"
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn simultaneous_connections_deduplicate_cleanly() {
        let secret = SpaceSecret::from_code("DEDVP-TEST1").unwrap();
        let host_a = test_host(100, "LowId", Os::Windows);
        let host_b = test_host(200, "HighId", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();

        node_a.connect_manual(node_b.local_addr());
        node_b.connect_manual(node_a.local_addr());

        let _ = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(node_a.connected_peers().len(), 1);
        assert_eq!(node_b.connected_peers().len(), 1);

        let expected = Message::Focus {
            driver: host_b.id,
            host: host_b.id,
            epoch: 3,
        };
        assert!(node_a.send(host_b.id, expected.clone()));
        let got = timeout(Duration::from_secs(2), async {
            while let Some(ev) = rx_b.recv().await {
                if let NetEvent::Message { message, .. } = ev {
                    return message;
                }
            }
            panic!("rx_b closed");
        })
        .await
        .expect("timed out waiting for message after dedup");
        assert_eq!(got, expected);

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn heartbeat_timeout_detects_silent_peer() {
        let secret = SpaceSecret::from_code("HEART-BEAT1").unwrap();
        let host_a = test_host(300, "Watcher", Os::Windows);
        let host_b = test_host(400, "SilentPeer", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let silent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let silent_addr = silent_listener.local_addr().unwrap();
        let member_psk = mem_b.member_psk;
        let state_b = mem_b.space_state.clone();
        let host_b_clone = host_b.clone();

        let silent_task = tokio::spawn(async move {
            let (stream, _) = silent_listener.accept().await.unwrap();
            let mut hs =
                transport::noise_handshake_responder(stream, id_b.noise_private(), |_| {
                    Ok(member_psk)
                })
                .await
                .unwrap();
            let _ = hs.reader.read_message().await.unwrap();
            hs.writer
                .write_message(&Message::Hello {
                    version: seam_proto::PROTOCOL_VERSION,
                    host: host_b_clone,
                    udp_port: 0,
                    udp_nonce: [0u8; 32],
                    space_state: Some(state_b),
                })
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(hs);
        });

        let mut cfg_a = loopback_config(host_a, id_a, mem_a);
        cfg_a.peer_timeout = Duration::from_millis(800);
        let (node_a, mut rx_a) = NetNode::start(cfg_a).await.unwrap();
        node_a.connect_manual(silent_addr);

        let _ = wait_for_peer_connected(&mut rx_a).await;
        let connected_at = Instant::now();

        let (disconnected_id, reason) = timeout(Duration::from_secs(3), async {
            while let Some(ev) = rx_a.recv().await {
                if let NetEvent::PeerDisconnected { host_id, reason, timed_out, .. } = ev {
                    assert!(timed_out);
                    return (host_id, reason);
                }
            }
            panic!("rx_a closed");
        })
        .await
        .expect("expected heartbeat timeout disconnect");

        let elapsed = connected_at.elapsed();
        assert_eq!(disconnected_id, host_b.id);
        assert!(
            reason.contains("heartbeat timeout"),
            "unexpected disconnect reason: {reason}"
        );
        assert!(
            elapsed >= Duration::from_millis(650) && elapsed <= Duration::from_millis(2000),
            "expected ~800 ms timeout, got {elapsed:?}"
        );

        node_a.shutdown();
        silent_task.abort();
    }

    #[tokio::test]
    async fn priority_queue_puts_input_ahead_of_bulk_messages() {
        let secret = SpaceSecret::from_code("PR10R-1TY01").unwrap();
        let host_a = test_host(500, "Sender", Os::Windows);
        let host_b = test_host(600, "Receiver", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();

        node_a.connect_manual(node_b.local_addr());
        let (_, sender) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        let bulk_count = 30usize;
        for i in 0..bulk_count {
            sender
                .send(Message::Layout(Layout::new(
                    i as u64,
                    host_a.id,
                    vec![Placement {
                        host: host_a.id,
                        display_id: 1,
                        gx: 0,
                        gy: 0,
                        w: 1920,
                        h: 1080,
                    }],
                )))
                .unwrap();
            sender
                .send(Message::Clipboard {
                    text: "X".repeat(32_000),
                })
                .unwrap();
        }
        let urgent = Message::Key {
            epoch: 1,
            motion_seq: 0,
            cum_dx: 0.0,
            cum_dy: 0.0,
            usage: 0x04,
            down: true,
            hops: 0,
        };
        sender.send(urgent.clone()).unwrap();

        let mut received = Vec::new();
        let total = bulk_count * 2 + 1;
        timeout(Duration::from_secs(5), async {
            while received.len() < total {
                let event = rx_b.recv().await.expect("receiver closed before all messages arrived");
                if let NetEvent::Message { message, .. } = event {
                    received.push(message);
                }
            }
        })
        .await
        .expect("timed out draining messages");

        let pos = received
            .iter()
            .position(|m| m == &urgent)
            .expect("urgent Key must arrive");
        assert!(
            pos < total - 1,
            "expected high-priority Key to overtake queued bulk messages (arrived at {pos}/{total})"
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn udp_blocked_falls_back_to_tcp_for_motion() {
        let secret = SpaceSecret::from_code("F4LLB-4CK01").unwrap();
        let host_a = test_host(710, "BlockedA", Os::Windows);
        let host_b = test_host(720, "BlockedB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let mut cfg_a = loopback_config(host_a.clone(), id_a, mem_a);
        cfg_a.ping_interval = Duration::from_millis(50);
        cfg_a.udp_fallback_timeout = Duration::from_millis(250);
        cfg_a.udp_fault.block_udp = true;

        let mut cfg_b = loopback_config(host_b.clone(), id_b, mem_b);
        cfg_b.ping_interval = Duration::from_millis(50);
        cfg_b.udp_fallback_timeout = Duration::from_millis(250);
        cfg_b.udp_fault.block_udp = true;

        let (node_a, mut rx_a) = NetNode::start(cfg_a).await.unwrap();
        let (node_b, mut rx_b) = NetNode::start(cfg_b).await.unwrap();

        node_a.connect_manual(node_b.local_addr());
        let (_, sender_a) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        // Wait for fallback timeout while pings flow -> UDP fallback engages automatically!
        let deadline = Instant::now() + Duration::from_secs(3);
        while !sender_a.is_udp_fallback() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            sender_a.is_udp_fallback(),
            "expected automatic TCP fallback when UDP is blocked"
        );
        assert_eq!(sender_a.link_quality().transport, "tcp-fallback");
        assert!(matches!(
            sender_a.send_datagram(DatagramLane::Audio, b"frame"),
            Err(NetError::UdpUnavailable)
        ));

        let m = Motion {
            epoch: 1,
            seq: 5,
            cum_dx: 77.0,
            cum_dy: -33.0,
        };
        sender_a.send_motion(m).unwrap();

        let got = timeout(Duration::from_secs(2), async {
            while let Some(ev) = rx_b.recv().await {
                if let NetEvent::Message {
                    message: Message::Motion(got_m),
                    ..
                } = ev
                {
                    return got_m;
                }
            }
            panic!("rx_b closed");
        })
        .await
        .expect("timed out waiting for TCP fallback Motion");
        assert_eq!(got, m);

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn udp_loss_20_percent_and_reordering_self_heals_cumulative_sum() {
        let secret = SpaceSecret::from_code("L0SS2-0RDR1").unwrap();
        let host_a = test_host(730, "LossyA", Os::Windows);
        let host_b = test_host(740, "ReceiverB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let mut cfg_a = loopback_config(host_a.clone(), id_a, mem_a);
        cfg_a.udp_fault = UdpFaultConfig {
            block_udp: false,
            drop_percent: 20,
            reorder_depth: 4,
            seed: 42,
            ..Default::default()
        };

        let applied_sum = Arc::new(Mutex::new((0u64, 0.0f64, 0.0f64, 0usize)));
        let applied_cb = Arc::clone(&applied_sum);

        let (node_a, mut rx_a) = NetNode::start(cfg_a).await.unwrap();
        let (node_b, mut rx_b) = NetNode::start_with_input_handler(
            loopback_config(host_b.clone(), id_b, mem_b),
            move |_from, ev| {
                if let NetInputEvent::Motion(m) = ev {
                    let mut st = applied_cb.lock().unwrap();
                    if m.seq > st.0 {
                        let dx = m.cum_dx - st.1;
                        let dy = m.cum_dy - st.2;
                        st.0 = m.seq;
                        st.1 += dx;
                        st.2 += dy;
                        st.3 += 1;
                    }
                }
            },
        )
        .await
        .unwrap();

        node_a.connect_manual(node_b.local_addr());
        let (_, sender_a) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        // Wait until keepalive confirms UDP.
        let deadline = Instant::now() + Duration::from_secs(2);
        while !sender_a.is_udp_active() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sender_a.is_udp_active());

        // Send 200 motion updates spaced gently so UDP tx processes each one individually, then a
        // final tail packet that arrives (or send a short tail burst so the last cumulative sum
        // lands despite 20% drops).
        let mut cum_dx = 0.0f64;
        let mut cum_dy = 0.0f64;
        let mut seq = 0u64;
        for i in 1..=200 {
            seq += 1;
            cum_dx += 3.5;
            cum_dy += if i % 2 == 0 { -1.25 } else { 2.75 };
            sender_a
                .send_motion(Motion {
                    epoch: 1,
                    seq,
                    cum_dx,
                    cum_dy,
                })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        // Final settling updates (same cumulative target, simulating real motion tail) so the
        // very last packet isn't the one dropped.
        for _ in 0..8 {
            seq += 1;
            sender_a
                .send_motion(Motion {
                    epoch: 1,
                    seq,
                    cum_dx,
                    cum_dy,
                })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let wait_deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < wait_deadline {
            let st = *applied_sum.lock().unwrap();
            if (st.1 - cum_dx).abs() < 1e-6 && (st.2 - cum_dy).abs() < 1e-6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let (last_seq, rx_dx, rx_dy, applied_cnt) = *applied_sum.lock().unwrap();
        assert!(
            applied_cnt > 0 && applied_cnt < 200,
            "expected some packets dropped/reordered, applied {applied_cnt}"
        );
        assert!(
            (rx_dx - cum_dx).abs() < 1e-6 && (rx_dy - cum_dy).abs() < 1e-6,
            "cumulative sum mismatch after 20% UDP loss + reorder: got ({rx_dx}, {rx_dy}), expected ({cum_dx}, {cum_dy}), last_seq={last_seq}"
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn benchmark_udp_motion_loopback_latency_and_jitter() {
        let secret = SpaceSecret::from_code("BENCH-VDP01").unwrap();
        let host_a = test_host(750, "BenchUdpA", Os::Windows);
        let host_b = test_host(760, "BenchUdpB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();

        node_a.connect_manual(node_b.local_addr());
        let (_, sender_a) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while !sender_a.is_udp_active() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sender_a.is_udp_active());

        // Run a 1-second 250 Hz active UDP bench (250 probes) over loopback.
        let report = node_a
            .bench_peer(host_b.id, Duration::from_secs(1), Duration::from_millis(4))
            .await
            .unwrap();
        println!(
            "seam-net UDP bench loopback (250Hz, 1s): transport={} sent={} recv={} loss={:.2}% rtt_p50={:.1}µs rtt_p99={:.1}µs rtt_max={:.1}µs jitter_p50={:.1}µs jitter_p99={:.1}µs gaps>8ms={} gaps>16ms={} tx={:.1}pkt/s({:.0}B/s) rx={:.1}pkt/s({:.0}B/s)",
            report.transport,
            report.sent,
            report.received,
            report.loss_pct,
            report.rtt.p50_us,
            report.rtt.p99_us,
            report.rtt.max_us,
            report.inter_arrival_jitter.p50_us,
            report.inter_arrival_jitter.p99_us,
            report.gaps_over_8ms,
            report.gaps_over_16ms,
            report.tx_packets_per_sec,
            report.tx_bytes_per_sec,
            report.rx_packets_per_sec,
            report.rx_bytes_per_sec
        );
        assert_eq!(report.transport, "udp");
        assert!(report.received > 100, "expected >100 UDP bench pongs");
        assert!(report.tx_packets_per_sec > 50.0 && report.tx_bytes_per_sec > 1000.0);
        assert!(
            report.rtt.p50_us < 2000.0,
            "expected UDP loopback p50 RTT < 2 ms, got {:.1} µs",
            report.rtt.p50_us
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn protocol_version_mismatch_is_rejected() {
        let secret = SpaceSecret::from_code("VERS1-M1SMA").unwrap();
        let host_a = test_host(900, "CurrentNode", Os::Windows);
        let host_b = test_host(901, "FutureNode", Os::MacOs);
        let peer_id = host_b.id;
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let member_psk = mem_b.member_psk;

        let bad_peer = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut hs =
                transport::noise_handshake_responder(stream, id_b.noise_private(), |_| {
                    Ok(member_psk)
                })
                .await
                .unwrap();
            let _ = hs.reader.read_message().await.unwrap();
            let _ = hs
                .writer
                .write_message(&Message::Hello {
                    version: seam_proto::PROTOCOL_VERSION + 99,
                    host: host_b,
                    udp_port: 0,
                    udp_nonce: [0u8; 32],
                    space_state: None,
                })
                .await;
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a, id_a, mem_a))
            .await
            .unwrap();
        node_a.connect_manual(addr);

        let err = timeout(Duration::from_secs(3), async {
            while let Some(ev) = rx_a.recv().await {
                match ev {
                    NetEvent::PeerConnected { .. } => panic!("mismatched version must not connect"),
                    NetEvent::DialError { error, host_id, .. } => {
                        assert_eq!(host_id, Some(peer_id));
                        return error;
                    }
                    _ => {}
                }
            }
            panic!("rx_a closed");
        })
        .await
        .expect("timed out waiting for version mismatch error");

        assert!(
            err.contains("version mismatch"),
            "expected version mismatch error, got: {err}"
        );

        node_a.shutdown();
        bad_peer.abort();
    }

    #[tokio::test]
    async fn healthy_peer_connection_not_replaced_by_redundant_redial() {
        let secret = SpaceSecret::from_code("H3ALT-HY001").unwrap();
        let host_a = test_host(1001, "LowId", Os::Windows);
        let host_b = test_host(2002, "HighId", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();

        node_b.connect_manual(node_a.local_addr());

        let (_, sender_a_to_b) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while (node_a.peer_latency_ms(host_b.id).is_none()
            || node_b.peer_latency_ms(host_a.id).is_none())
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(node_a.peer_latency_ms(host_b.id).is_some());
        assert!(node_b.peer_latency_ms(host_a.id).is_some());

        node_a.connect_manual(node_b.local_addr());
        tokio::time::sleep(Duration::from_millis(200)).await;

        sender_a_to_b
            .send(Message::Key {
                epoch: 1,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                usage: 0x04,
                down: false,
                hops: 0,
            })
            .expect("original healthy link sender must not be closed");

        let mut saw_key_up = false;
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_deadline {
            match timeout(Duration::from_millis(200), rx_b.recv()).await {
                Ok(Some(NetEvent::PeerLinkReplaced { .. })) => {
                    panic!("healthy link must not be replaced by redundant canonical redial");
                }
                Ok(Some(NetEvent::PeerDisconnected { .. })) => {
                    panic!("healthy link must not disconnect on redundant canonical redial");
                }
                Ok(Some(NetEvent::Message {
                    message:
                        Message::Key {
                            usage: 0x04,
                            down: false,
                            ..
                        },
                    ..
                })) => {
                    saw_key_up = true;
                    break;
                }
                Ok(Some(_)) | Err(_) => {}
                Ok(None) => break,
            }
        }
        assert!(saw_key_up, "message on original link must still arrive");

        while let Ok(ev) = rx_a.try_recv() {
            assert!(
                !matches!(
                    ev,
                    NetEvent::PeerLinkReplaced { .. } | NetEvent::PeerDisconnected { .. }
                ),
                "unexpected link disruption on A: {ev:?}"
            );
        }

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn link_replacement_emits_peer_link_replaced_and_connection_lost() {
        use tokio::net::TcpStream;

        let secret = SpaceSecret::from_code("R3PLA-CE001").unwrap();
        let host_a = test_host(1100, "PeerA", Os::Windows);
        let host_b = test_host(2200, "ReceiverB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);
        let member_psk = mem_a.member_psk;
        let state_a = mem_a.space_state.clone();

        let input_events: Arc<Mutex<Vec<(seam_proto::HostId, NetInputEvent)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let input_events_cb = Arc::clone(&input_events);

        let (node_b, mut rx_b) = NetNode::start_with_input_handler(
            loopback_config(host_b.clone(), id_b, mem_b),
            move |from, ev| {
                input_events_cb.lock().unwrap().push((from, ev));
            },
        )
        .await
        .unwrap();

        let s1 = TcpStream::connect(node_b.local_addr()).await.unwrap();
        let mut hs1 = timeout(Duration::from_secs(5), transport::noise_handshake_initiator(
            s1,
            CONN_MODE_MEMBER,
            id_a.noise_private(),
            &member_psk,
        ))
        .await.expect("loopback Noise handshake timed out")
        .unwrap();
        hs1.writer
            .write_message(&Message::Hello {
                version: seam_proto::PROTOCOL_VERSION,
                host: host_a.clone(),
                udp_port: 0,
                udp_nonce: [1u8; 32],
                space_state: Some(state_a.clone()),
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(5), hs1.reader.read_message()).await.expect("first peer Hello timed out").unwrap();
        let _ = wait_for_peer_connected(&mut rx_b).await;

        hs1.writer
            .write_message(&Message::Key {
                epoch: 1,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                usage: 0x04,
                down: true,
                hops: 0,
            })
            .await
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if input_events.lock().unwrap().iter().any(|(_, ev)| {
                matches!(
                    ev,
                    NetInputEvent::Message(Message::Key {
                        usage: 0x04,
                        down: true,
                        ..
                    })
                )
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let s2 = TcpStream::connect(node_b.local_addr()).await.unwrap();
        let mut hs2 = timeout(Duration::from_secs(5), transport::noise_handshake_initiator(
            s2,
            CONN_MODE_MEMBER,
            id_a.noise_private(),
            &member_psk,
        ))
        .await.expect("loopback Noise handshake timed out")
        .unwrap();
        hs2.writer
            .write_message(&Message::Hello {
                version: seam_proto::PROTOCOL_VERSION,
                host: host_a.clone(),
                udp_port: 0,
                udp_nonce: [2u8; 32],
                space_state: Some(state_a),
            })
            .await
            .unwrap();
        timeout(Duration::from_secs(5), hs2.reader.read_message()).await.expect("replacement peer Hello timed out").unwrap();

        let mut saw_replaced = false;
        let mut saw_reconnected = false;
        timeout(Duration::from_secs(2), async {
            while let Some(ev) = rx_b.recv().await {
                match ev {
                    NetEvent::PeerLinkReplaced { host_id } if host_id == host_a.id => {
                        assert!(
                            !saw_reconnected,
                            "PeerLinkReplaced must precede PeerConnected"
                        );
                        saw_replaced = true;
                    }
                    NetEvent::PeerConnected { host, .. } if host.id == host_a.id => {
                        saw_reconnected = true;
                        break;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("timed out waiting for PeerLinkReplaced + PeerConnected");
        assert!(saw_replaced);
        assert!(saw_reconnected);

        assert!(
            input_events
                .lock()
                .unwrap()
                .iter()
                .any(|(id, ev)| *id == host_a.id && matches!(ev, NetInputEvent::ConnectionLost)),
            "expected NetInputEvent::ConnectionLost on link replacement"
        );

        drop((hs1, hs2));
        node_b.shutdown();
    }

    #[tokio::test]
    async fn inbound_port_scans_silent_and_wrong_code_rate_limited() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpStream;

        let secret = SpaceSecret::from_code("SC4NN-3R001").unwrap();
        let wrong_secret = SpaceSecret::from_code("WR0NG-C0DE2").unwrap();
        let host = test_host(3001, "Listener", Os::Windows);
        let id = NodeIdentity::generate();
        let probe_id = NodeIdentity::generate();
        let mem = test_solo_owner_membership(&host, &id, &secret);

        let (node, mut rx) = NetNode::start(loopback_config(host, id, mem))
            .await
            .unwrap();
        let addr = node.local_addr();

        {
            let s = TcpStream::connect(addr).await.unwrap();
            drop(s);
        }
        {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let _ = s
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await;
            let _ = s.shutdown().await;
        }
        {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let _ = s.write_all(&[0x00, 0x04, 1, 2, 3, 4]).await;
            let _ = s.shutdown().await;
        }

        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Ok(ev) = rx.try_recv() {
            panic!("port scan probes must not emit NetEvent to UI; got {ev:?}");
        }

        for _ in 0..3 {
            let s = TcpStream::connect(addr).await.unwrap();
            let _ = transport::noise_handshake_initiator(
                s,
                CONN_MODE_JOIN,
                probe_id.noise_private(),
                wrong_secret.psk(),
            )
            .await;
        }

        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut alerts = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            alerts.push(ev);
        }
        assert_eq!(
            alerts.len(),
            1,
            "expected exactly 1 rate-limited wrong-code alert, got: {alerts:?}"
        );

        node.shutdown();
    }

    /// Wave-1 open risk fix: asymmetric UDP firewall where A->B UDP is blocked while B->A UDP
    /// succeeds. A MUST detect via B's TCP Ping/Pong `udp_rx_seen == false` that B isn't
    /// receiving A's UDP and fall back to TCP for A->B Motion, while B sees A's
    /// `udp_rx_seen == true` and keeps using fast UDP for B->A Motion!
    #[tokio::test]
    async fn asymmetric_udp_firewall_falls_back_only_in_blocked_direction() {
        let secret = SpaceSecret::from_code("4SYMM-VDP01").unwrap();
        let host_a = test_host(4100, "AsymA", Os::Windows);
        let host_b = test_host(4200, "AsymB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let mut cfg_a = loopback_config(host_a.clone(), id_a, mem_a);
        cfg_a.ping_interval = Duration::from_millis(50);
        cfg_a.udp_fallback_timeout = Duration::from_millis(250);
        // Block ONLY A's outgoing UDP (A->B dropped; B->A arrives cleanly at A!).
        cfg_a.udp_fault.block_udp = true;

        let mut cfg_b = loopback_config(host_b.clone(), id_b, mem_b);
        cfg_b.ping_interval = Duration::from_millis(50);
        cfg_b.udp_fallback_timeout = Duration::from_millis(250);
        cfg_b.udp_fault.block_udp = false;

        let (node_a, mut rx_a) = NetNode::start(cfg_a).await.unwrap();
        let (node_b, mut rx_b) = NetNode::start(cfg_b).await.unwrap();

        node_a.connect_manual(node_b.local_addr());
        let (_, sender_a_to_b) = wait_for_peer_connected(&mut rx_a).await;
        let (_, sender_b_to_a) = wait_for_peer_connected(&mut rx_b).await;

        // Wait for A's fallback timeout + Ping/Pong exchange.
        let deadline = Instant::now() + Duration::from_secs(3);
        while (!sender_a_to_b.is_udp_fallback() || !sender_b_to_a.is_udp_active())
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            sender_a_to_b.is_udp_fallback(),
            "A->B MUST fall back to TCP because B reports udp_rx_seen == false"
        );
        assert!(
            sender_b_to_a.is_udp_active() && !sender_b_to_a.is_udp_fallback(),
            "B->A MUST stay on UDP because A reports udp_rx_seen == true"
        );

        // Motion A->B arrives via TCP fallback!
        let m_ab = Motion {
            epoch: 2,
            seq: 1,
            cum_dx: 55.0,
            cum_dy: -12.0,
        };
        sender_a_to_b.send_motion(m_ab).unwrap();
        let got_b = timeout(Duration::from_secs(2), async {
            while let Some(ev) = rx_b.recv().await {
                if let NetEvent::Message {
                    message: Message::Motion(m),
                    ..
                } = ev
                {
                    return m;
                }
            }
            panic!("rx_b closed");
        })
        .await
        .expect("timed out waiting for A->B TCP fallback motion");
        assert_eq!(got_b, m_ab);

        // Motion B->A arrives via UDP!
        let m_ba = Motion {
            epoch: 2,
            seq: 1,
            cum_dx: -30.0,
            cum_dy: 40.0,
        };
        sender_b_to_a.send_motion(m_ba).unwrap();
        let got_a = timeout(Duration::from_secs(2), async {
            while let Some(ev) = rx_a.recv().await {
                if let NetEvent::Message {
                    message: Message::Motion(m),
                    ..
                } = ev
                {
                    return m;
                }
            }
            panic!("rx_a closed");
        })
        .await
        .expect("timed out waiting for B->A UDP motion");
        assert_eq!(got_a, m_ba);

        node_a.shutdown();
        node_b.shutdown();
    }

    /// Loopback test verifying per-IP backoff on `NetNode`: 5 failed join attempts from 127.0.0.1
    /// engage backoff so even a valid 6th join attempt is rejected until the backoff elapses,
    /// after which the valid join succeeds cleanly.
    #[tokio::test]
    async fn per_ip_backoff_blocks_after_5_failures_then_recovers() {
        let good_secret = SpaceSecret::from_code_and_password("B4CK0-FF001", Some("secret")).unwrap();
        let bad_secret = SpaceSecret::from_code_and_password("B4CK0-FF001", Some("wrong")).unwrap();
        let owner_host = test_host(5100, "Owner", Os::Windows);
        let joiner_host = test_host(5200, "Joiner", Os::MacOs);
        let owner_id = NodeIdentity::generate();
        let joiner_id = NodeIdentity::generate();
        let owner_mem = test_solo_owner_membership(&owner_host, &owner_id, &good_secret);

        let mut cfg = loopback_config(owner_host, owner_id, owner_mem);
        cfg.ip_backoff = IpBackoffConfig {
            window: Duration::from_secs(60),
            threshold: 5,
            base_backoff: Duration::from_millis(350),
            max_backoff: Duration::from_secs(5),
        };
        let (owner_node, _rx) = NetNode::start(cfg).await.unwrap();
        let addr = owner_node.local_addr();

        // 5 failed attempts with wrong password -> all return WrongCredentials.
        for _ in 0..5 {
            let res = try_join_addr(addr, joiner_host.clone(), &joiner_id, bad_secret.psk()).await;
            assert_eq!(res.unwrap_err(), JoinError::WrongCredentials);
        }

        // Wait briefly so the 5th responder task has recorded the failure.
        tokio::time::sleep(Duration::from_millis(40)).await;

        // 6th attempt with CORRECT password during active backoff window is dropped by backoff!
        let during_backoff =
            try_join_addr(addr, joiner_host.clone(), &joiner_id, good_secret.psk()).await;
        assert!(
            during_backoff.is_err(),
            "6th attempt during per-IP backoff must be rejected even with valid credentials"
        );

        // After the 350ms backoff expires, the valid join succeeds!
        tokio::time::sleep(Duration::from_millis(420)).await;
        let after_backoff =
            try_join_addr(addr, joiner_host.clone(), &joiner_id, good_secret.psk())
                .await
                .expect("valid join after per-IP backoff expiry must succeed");
        assert!(space_state_has_member(
            &after_backoff.space_state,
            joiner_host.id,
            joiner_id.noise_public()
        ));

        owner_node.shutdown();
    }

    /// Tampered or forged `SpaceState` sent over an established peer link MUST be rejected.
    #[tokio::test]
    async fn tampered_space_state_rejected_over_wire() {
        let secret = SpaceSecret::from_code("T4MP3-R0001").unwrap();
        let host_a = test_host(6100, "OwnerA", Os::Windows);
        let host_b = test_host(6200, "MemberB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);
        let initial_ver = mem_b.space_state.version;

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b.clone(), mem_b))
            .await
            .unwrap();

        node_a.connect_manual(node_b.local_addr());
        let (_, sender_a) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        // 1. Send a tampered SpaceState (higher version, flipped allow_joins, invalid signature).
        let mut tampered = node_a.membership().space_state.clone();
        tampered.version += 10;
        tampered.allow_joins = false;
        sender_a.send(Message::SpaceState(tampered)).unwrap();

        // 2. Send a SpaceState forged with non-owner's Ed25519 key (higher version).
        let mut forged = node_a.membership().space_state.clone();
        forged.version += 20;
        forged.members.retain(|m| m.host_id == host_a.id);
        sign_space_state(&mut forged, &id_b);
        sender_a.send(Message::SpaceState(forged)).unwrap();

        tokio::time::sleep(Duration::from_millis(150)).await;

        // Node B MUST still have the original version and still be a member!
        let b_state = node_b.membership().space_state.clone();
        assert_eq!(b_state.version, initial_ver);
        assert!(b_state.allow_joins);
        assert_eq!(b_state.members.len(), 2);

        while let Ok(ev) = rx_b.try_recv() {
            assert!(
                !matches!(
                    ev,
                    NetEvent::SpaceStateUpdated(_) | NetEvent::RemovedFromSpace(_)
                ),
                "tampered SpaceState must never emit SpaceStateUpdated or RemovedFromSpace: {ev:?}"
            );
        }

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn space_state_caps_names_members_and_blocks_owner_id_clobber() {
        let owner_host = test_host(7100, &"X".repeat(500), Os::Windows);
        let owner_id = NodeIdentity::generate();
        let st = create_initial_space_state(&owner_host, "Y".repeat(500), false, &owner_id);
        assert!(st.name.len() <= MAX_NAME_LEN);
        assert!(st.members[0].name.len() <= MAX_NAME_LEN);
        assert!(verify_space_state_self(&st));

        // Nil HostId rejected.
        let nil_host = HostInfo {
            id: Uuid::nil(),
            name: "Nil".into(),
            os: Os::Windows,
            displays: Vec::new(),
        };
        assert!(space_state_admit_member(&st, &nil_host, [7u8; 32], &owner_id).is_err());

        // Re-admitting owner's static_pub under a different HostId must fail (cannot clobber owner_id).
        let spoof_owner = test_host(7101, "Spoof", Os::MacOs);
        assert!(
            space_state_admit_member(&st, &spoof_owner, *owner_id.noise_public(), &owner_id)
                .is_err()
        );

        // Oversized member name gets safely sanitized/truncated so SpaceState stays under MAX_FRAME_SIZE.
        let long_host = test_host(7102, &format!("Bad\x00\x07Name{}", "Z".repeat(400)), Os::MacOs);
        let id2 = NodeIdentity::generate();
        let st2 = space_state_admit_member(&st, &long_host, *id2.noise_public(), &owner_id).unwrap();
        let m2 = st2.members.iter().find(|m| m.host_id == long_host.id).unwrap();
        assert!(m2.name.len() <= MAX_NAME_LEN);
        assert!(!m2.name.chars().any(|c| c.is_control()));
        assert!(verify_space_state_self(&st2));

        // Member cap (MAX_SPACE_MEMBERS) enforced.
        let mut cur = st;
        for i in 1..MAX_SPACE_MEMBERS {
            let h = test_host(7200 + i as u128, &format!("Peer{i}"), Os::Windows);
            let k = NodeIdentity::generate();
            cur = space_state_admit_member(&cur, &h, *k.noise_public(), &owner_id).unwrap();
        }
        assert_eq!(cur.members.len(), MAX_SPACE_MEMBERS);
        let overflow_h = test_host(7999, "Overflow", Os::Windows);
        let overflow_k = NodeIdentity::generate();
        assert_eq!(
            space_state_admit_member(&cur, &overflow_h, *overflow_k.noise_public(), &owner_id)
                .unwrap_err(),
            JOIN_REPLY_FULL
        );
    }

    #[tokio::test]
    async fn connect_manual_wait_does_not_replace_fresh_connection() {
        let secret = SpaceSecret::from_code("N0R3P-L4C31").unwrap();
        let host_a = test_host(8100, "ManualA", Os::Windows);
        let host_b = test_host(8200, "ManualB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();

        let pid = node_a
            .connect_manual_wait(node_b.local_addr())
            .await
            .expect("connect_manual_wait");
        assert_eq!(pid, host_b.id);
        let _ = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        // Wait briefly and verify NO spurious PeerLinkReplaced was emitted by manual_dial_loop!
        tokio::time::sleep(Duration::from_millis(200)).await;
        while let Ok(ev) = rx_a.try_recv() {
            assert!(
                !matches!(ev, NetEvent::PeerLinkReplaced { .. }),
                "connect_manual_wait must not trigger duplicate reconnect replacement: {ev:?}"
            );
        }
        while let Ok(ev) = rx_b.try_recv() {
            assert!(
                !matches!(ev, NetEvent::PeerLinkReplaced { .. }),
                "responder must not observe duplicate link replacement: {ev:?}"
            );
        }

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn per_ip_concurrent_handshake_cap_and_joins_closed_backoff() {
        use tokio::net::TcpStream;

        let secret = SpaceSecret::from_code_and_password("CL0S3-DJ01N", Some("pw123")).unwrap();
        let owner_host = test_host(8300, "OwnerClosed", Os::Windows);
        let joiner_host = test_host(8301, "JoinerClosed", Os::MacOs);
        let owner_id = NodeIdentity::generate();
        let joiner_id = NodeIdentity::generate();
        let mut owner_mem = test_solo_owner_membership(&owner_host, &owner_id, &secret);
        owner_mem.space_state =
            space_state_set_allow_joins(&owner_mem.space_state, false, &owner_id).unwrap();

        let mut cfg = loopback_config(owner_host, owner_id, owner_mem);
        cfg.ip_backoff = IpBackoffConfig {
            window: Duration::from_secs(60),
            threshold: 5,
            base_backoff: Duration::from_millis(300),
            max_backoff: Duration::from_secs(5),
        };
        let (owner_node, _rx) = NetNode::start(cfg).await.unwrap();
        let addr = owner_node.local_addr();

        // 1. Holding MAX_INBOUND_HANDSHAKES_PER_IP stalled connections from 127.0.0.1 causes
        //    excess concurrent connections from the same IP to be dropped immediately.
        let mut stalled = Vec::new();
        for _ in 0..MAX_INBOUND_HANDSHAKES_PER_IP {
            stalled.push(TcpStream::connect(addr).await.unwrap());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let extra_res = try_join_addr(addr, joiner_host.clone(), &joiner_id, secret.psk()).await;
        assert!(extra_res.is_err());
        drop(stalled);
        tokio::time::sleep(Duration::from_millis(60)).await;

        // 2. Repeated joins while allow_joins == false must NOT reset backoff; after threshold
        //    attempts, per-IP backoff kicks in and blocks further probes.
        let mut saw_joins_closed = 0usize;
        let mut saw_backoff_drop = false;
        for _ in 0..7 {
            match try_join_addr(addr, joiner_host.clone(), &joiner_id, secret.psk()).await {
                Err(JoinError::JoinsClosed) => saw_joins_closed += 1,
                Err(_) => saw_backoff_drop = true,
                Ok(_) => panic!("join must never succeed while allow_joins is false"),
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        assert!(saw_joins_closed >= 1);
        assert!(
            saw_backoff_drop,
            "repeated join probes while allow_joins=false must trigger per-IP backoff"
        );

        owner_node.shutdown();
    }

    #[tokio::test]
    async fn default_peer_timeout_is_at_least_3s_and_udp_traffic_keeps_link_alive_across_tcp_silence()
    {
        // Regression guard: default heartbeat timeout must be >= 3 s for Wi-Fi jitter tolerance.
        assert!(
            DEFAULT_PEER_TIMEOUT >= Duration::from_secs(3),
            "DEFAULT_PEER_TIMEOUT ({DEFAULT_PEER_TIMEOUT:?}) must be >= 3 s"
        );

        let secret = SpaceSecret::from_code("KD999-A2345").unwrap();
        let host_a = test_host(8400, "UdpAliveA", Os::Windows);
        let host_b = test_host(8401, "UdpAliveB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        // Configure BOTH sides with a very long TCP ping interval (10 s) so TCP is completely
        // silent after handshake, while UDP keepalives flow every 40 ms and `peer_timeout` is
        // 350 ms. Active UDP traffic MUST keep the peer alive well past 350 ms!
        let mut cfg_a = loopback_config(host_a.clone(), id_a, mem_a);
        cfg_a.ping_interval = Duration::from_secs(10);
        cfg_a.peer_timeout = Duration::from_millis(350);
        cfg_a.udp_keepalive_interval = Duration::from_millis(40);

        let mut cfg_b = loopback_config(host_b.clone(), id_b, mem_b);
        cfg_b.ping_interval = Duration::from_secs(10);
        cfg_b.peer_timeout = Duration::from_millis(350);
        cfg_b.udp_keepalive_interval = Duration::from_millis(40);

        let (node_a, mut rx_a) = NetNode::start(cfg_a).await.unwrap();
        let (node_b, mut rx_b) = NetNode::start(cfg_b).await.unwrap();

        node_a.connect_manual(node_b.local_addr());
        let _ = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        // Wait 750 ms (> 2x peer_timeout = 350 ms) with zero TCP pings after initial tick.
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(
            node_a.connected_peers().iter().any(|p| p.id == host_b.id),
            "node_a dropped peer despite active UDP keepalive traffic"
        );
        assert!(
            node_b.connected_peers().iter().any(|p| p.id == host_a.id),
            "node_b dropped peer despite active UDP keepalive traffic"
        );
        while let Ok(ev) = rx_a.try_recv() {
            assert!(
                !matches!(ev, NetEvent::PeerDisconnected { .. }),
                "unexpected PeerDisconnected while UDP traffic was active: {ev:?}"
            );
        }

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn peer_handle_conn_id_matches_disconnect_and_increases_on_reconnect() {
        let secret = SpaceSecret::from_code("KD998-B2345").unwrap();
        let host_a = test_host(8501, "ConnIdA", Os::Windows);
        let host_b = test_host(8502, "ConnIdB", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) =
            NetNode::start(loopback_config(host_a.clone(), id_a, mem_a)).await.unwrap();
        let (node_b1, mut rx_b1) =
            NetNode::start(loopback_config(host_b.clone(), id_b.clone(), mem_b.clone()))
                .await
                .unwrap();

        node_a.connect_manual(node_b1.local_addr());
        let first_conn_id = timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx_a.recv().await {
                if let NetEvent::PeerConnected { host, sender, .. } = ev {
                    if host.id == host_b.id {
                        return sender.conn_id();
                    }
                }
            }
            panic!("rx_a closed before first connect");
        })
        .await
        .expect("first connect");
        let _ = wait_for_peer_connected(&mut rx_b1).await;

        node_b1.shutdown();
        let disconnected_conn_id = timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx_a.recv().await {
                if let NetEvent::PeerDisconnected {
                    host_id, conn_id, ..
                } = ev
                {
                    if host_id == host_b.id {
                        return conn_id;
                    }
                }
            }
            panic!("rx_a closed before disconnect");
        })
        .await
        .expect("disconnect event");
        assert_eq!(disconnected_conn_id, first_conn_id);

        // Reconnect a new instance of B and verify conn_id strictly increased.
        let (node_b2, mut rx_b2) =
            NetNode::start(loopback_config(host_b.clone(), id_b, mem_b)).await.unwrap();
        node_a.connect_manual(node_b2.local_addr());
        let second_conn_id = timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx_a.recv().await {
                if let NetEvent::PeerConnected { host, sender, .. } = ev {
                    if host.id == host_b.id {
                        return sender.conn_id();
                    }
                }
            }
            panic!("rx_a closed before second connect");
        })
        .await
        .expect("second connect");
        let _ = wait_for_peer_connected(&mut rx_b2).await;
        assert!(second_conn_id > first_conn_id);

        node_a.shutdown();
        node_b2.shutdown();
    }

    #[tokio::test]
    async fn adaptive_motion_coalescing_reduces_1000hz_bandwidth_and_preserves_cumulative_delta() {
        let secret = SpaceSecret::from_code("C0AL3-SCE01").unwrap();
        let host_a = test_host(1200, "HighRateMouse", Os::Windows);
        let host_b = test_host(1201, "ReceiverMac", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let rx_state = Arc::new(Mutex::new((0u64, 0.0f64, 0.0f64)));
        let rx_cb = Arc::clone(&rx_state);
        let (tail_tx, tail_rx) = flume::bounded(2);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start_with_input_handler(
            loopback_config(host_b.clone(), id_b, mem_b),
            move |_from, ev| {
                if let NetInputEvent::Motion(m) = ev {
                    let mut st = rx_cb.lock().unwrap();
                    st.0 += 1;
                    st.1 = m.cum_dx;
                    st.2 = m.cum_dy;
                    if m.seq > 500 {
                        let _ = tail_tx.try_send((m.seq, Instant::now()));
                    }
                }
            },
        )
        .await
        .unwrap();

        node_a.connect_manual(node_b.local_addr());
        let (_, sender_a) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while !sender_a.is_udp_active() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sender_a.is_udp_active());

        // Simulate a 500 ms 1000 Hz gaming mouse burst (500 motion events, 1 ms apart).
        let (tx_pkts_0, tx_bytes_0) = sender_a.udp_tx_counters();
        let start = Instant::now();
        let mut cum_dx = 0.0f64;
        let mut cum_dy = 0.0f64;
        for seq in 1..=500u64 {
            cum_dx += 1.5;
            cum_dy -= 0.5;
            sender_a
                .send_motion(Motion {
                    epoch: 1,
                    seq,
                    cum_dx,
                    cum_dy,
                })
                .unwrap();
            let target = start + Duration::from_millis(seq);
            let now = Instant::now();
            if target > now {
                std::thread::sleep(target - now);
            }
        }
        let elapsed_s = start.elapsed().as_secs_f64();

        // Wait for the final coalesced motion packet to arrive.
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_deadline {
            let st = *rx_state.lock().unwrap();
            if (st.1 - cum_dx).abs() < 1e-6 && (st.2 - cum_dy).abs() < 1e-6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let (tx_pkts_1, tx_bytes_1) = sender_a.udp_tx_counters();
        let sent_pkts = tx_pkts_1 - tx_pkts_0;
        let sent_bytes = tx_bytes_1 - tx_bytes_0;
        let pkt_per_sec = sent_pkts as f64 / elapsed_s;
        let bytes_per_sec = sent_bytes as f64 / elapsed_s;
        let (rx_cnt, rx_dx, rx_dy) = *rx_state.lock().unwrap();
        println!(
            "1000Hz motion burst (500 events in {:.0}ms): tx_pkts={} ({:.1} pkt/s) tx_bytes={} ({:.0} B/s, avg {:.1} B/pkt) rx_cnt={}",
            elapsed_s * 1000.0,
            sent_pkts,
            pkt_per_sec,
            sent_bytes,
            bytes_per_sec,
            sent_bytes as f64 / sent_pkts.max(1) as f64,
            rx_cnt
        );

        assert!((rx_dx - cum_dx).abs() < 1e-6 && (rx_dy - cum_dy).abs() < 1e-6);
        // Coalescing must cut 500 events down substantially (allow for startup and scheduling jitter).
        assert!(
            sent_pkts < 350,
            "expected adaptive coalescing to reduce 500 events below 350 UDP datagrams, got {sent_pkts}"
        );
        // Compact motion datagrams must average ~44 bytes (well below v0.2's 65 bytes).
        assert!(
            sent_bytes <= sent_pkts * 46,
            "expected compact 44-byte motion datagrams, got avg {:.1} B/pkt",
            sent_bytes as f64 / sent_pkts.max(1) as f64
        );

        // Send two moves after idle, then stop completely. The second move must reach the
        // receiver on its own pacing deadline, including on Windows with default timers.
        let mut tails = Vec::new();
        for seq in (501..533).step_by(2) {
            tokio::time::sleep(Duration::from_millis(20)).await;
            for sample in [seq, seq + 1] {
                let sent = Instant::now();
                sender_a.send_motion(Motion { epoch: 1, seq: sample, cum_dx, cum_dy }).unwrap();
                let (received, at) = timeout(Duration::from_secs(1), tail_rx.recv_async())
                    .await.unwrap().unwrap();
                assert_eq!(received, sample);
                if sample == seq + 1 {
                    tails.push(at.duration_since(sent).as_micros() as u64);
                }
            }
        }
        let tail = LatencySummary::from_samples(&tails);
        println!("coalesced motion tail: p50={:.0}µs p99={:.0}µs", tail.p50_us, tail.p99_us);
        assert!(tail.p50_us < 8_000.0, "motion tail missed its 2–3 ms tick: {tail:?}");

        node_a.shutdown();
        node_b.shutdown();
    }

    #[tokio::test]
    async fn audio_datagram_lane_roundtrip_and_link_quality_metrics() {
        let secret = SpaceSecret::from_code("A4D10-LANE1").unwrap();
        let host_a = test_host(1210, "AudioSender", Os::Windows);
        let host_b = test_host(1211, "AudioSink", Os::MacOs);
        let id_a = NodeIdentity::generate();
        let id_b = NodeIdentity::generate();
        let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);

        let (node_a, mut rx_a) = NetNode::start(loopback_config(host_a.clone(), id_a, mem_a))
            .await
            .unwrap();
        let (node_b, mut rx_b) = NetNode::start(loopback_config(host_b.clone(), id_b, mem_b))
            .await
            .unwrap();

        type AudioRxLog = Vec<(Uuid, DatagramLane, Vec<u8>)>;
        let received_audio: Arc<Mutex<AudioRxLog>> = Arc::new(Mutex::new(Vec::new()));
        let rx_audio_cb = Arc::clone(&received_audio);
        node_b.set_datagram_handler(Some(Arc::new(move |from, lane, payload| {
            rx_audio_cb.lock().unwrap().push((from, lane, payload));
        })));

        node_a.connect_manual(node_b.local_addr());
        let (_, sender_a) = wait_for_peer_connected(&mut rx_a).await;
        let _ = wait_for_peer_connected(&mut rx_b).await;

        let deadline = Instant::now() + Duration::from_secs(2);
        while !sender_a.is_udp_active() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sender_a.is_udp_active());

        // Send 5 audio frames via PeerHandle::send_datagram and verify arrival on B.
        assert!(sender_a.is_audio_available());
        for i in 0..5u8 {
            let frame = vec![0xA0 + i; 160];
            sender_a.send_datagram(DatagramLane::Audio, &frame).unwrap();
        }
        let audio_deadline = Instant::now() + Duration::from_secs(2);
        while received_audio.lock().unwrap().len() < 5 && Instant::now() < audio_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        {
            let got = received_audio.lock().unwrap();
            assert_eq!(got.len(), 5, "expected all 5 encrypted audio datagrams");
            for (i, (from, lane, payload)) in got.iter().enumerate() {
                assert_eq!(*from, host_a.id);
                assert_eq!(*lane, DatagramLane::Audio);
                assert_eq!(payload, &vec![0xA0 + i as u8; 160]);
            }
        }

        // Clearing a custom handler restores delivery through the node event stream.
        node_b.set_datagram_handler(None);
        sender_a.send_datagram(DatagramLane::Audio, b"event").unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let NetEvent::Datagram { from, lane, payload } = rx_b.recv().await.unwrap() {
                    assert_eq!((from, lane), (host_a.id, DatagramLane::Audio));
                    assert_eq!(payload, b"event");
                    break;
                }
            }
        })
        .await
        .unwrap();

        // Wait for at least 2 TCP Ping/Pong samples so link_quality populates rttMs & jitterMs.
        tokio::time::timeout(Duration::from_secs(3), async {
            while sender_a.link_quality().jitter_ms.is_none() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let link = sender_a.link_quality();
        assert_eq!(link.transport, "udp");
        assert!(link.rtt_ms.is_some(), "expected rtt_ms in link quality");
        assert!(link.jitter_ms.is_some(), "expected jitter_ms in link quality");
        assert_eq!(link.loss_pct, 0.0);

        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn packet_loss_tracker_handles_loss_and_reordering() {
        let mut lt = stats::PacketLossTracker::new();
        let now = Instant::now();
        for s in 1..=10u64 {
            lt.record(s, now);
        }
        assert_eq!(lt.loss_pct(), 0.0);

        // Skip seq 11 and 12 (2 lost out of 20 -> 10.0%).
        for s in 13..=20u64 {
            lt.record(s, now);
        }
        assert!((lt.loss_pct() - 10.0).abs() < 0.01, "got {}", lt.loss_pct());

        // Late out-of-order arrival of seq 11 recovers 1 packet (1 lost out of 20 -> 5.0%).
        lt.record(11, now);
        assert!((lt.loss_pct() - 5.0).abs() < 0.01, "got {}", lt.loss_pct());

        // A late packet from the previous reporting window cannot hide a new loss.
        let later = now + Duration::from_secs(6);
        lt.record(22, later);
        lt.record(12, later);
        assert_eq!(lt.loss_pct(), 50.0);
        lt.record(21, later);
        assert_eq!(lt.loss_pct(), 0.0);

        let mut new_session = stats::PacketLossTracker::new();
        new_session.record(2, now);
        assert_eq!(new_session.loss_pct(), 0.0);
    }
}
