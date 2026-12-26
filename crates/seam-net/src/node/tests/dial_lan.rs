//! Selection fixtures use loopback ports as opaque identities. Actual connects
//! in these tests are local. No interface lookup, discovery or external traffic.
use super::*;
use tokio::io::AsyncReadExt;
use tokio::net::TcpListener;

fn endpoint(port: u16) -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, port))
}

async fn wired_connect(on: bool, interrupt: bool) {
    let ((a, id, mem), (b, _, _)) = two_member_setup();
    let (node, _events) = lan::TEST_SWITCH
        .scope(on, NetNode::start(local_net_config(a, id, mem)))
        .await
        .unwrap();
    let (one, two) = listeners().await;
    let first = one.local_addr().unwrap();
    let direct = two.local_addr().unwrap();
    let candidates = [first, direct];
    if let Some(registry) = &node.shared.dial_lan {
        for addr in candidates {
            registry.authenticated(b.id, addr, true, 0);
        }
    }
    let signals = interrupt.then(Arc::<lan::Interruption>::default);
    let route = lan::TestRoute {
        direct,
        interrupt: signals.clone(),
    };
    let dial = lan::TEST_ROUTE.scope(route, lan::connect(&node.shared, b.id, &candidates, false));
    let manual = async {
        if let Some(signals) = signals {
            signals.first_failed.notified().await;
            let _guard = node.shared.dial_lan.as_ref().unwrap().manual().await;
        }
    };
    let (result, ()) = timeout(Duration::from_secs(2), async { tokio::join!(dial, manual) })
        .await
        .expect("dial did not finish");
    assert!(result.is_some_and(|(addr, _)| addr == if on { direct } else { first }));
    if on {
        assert!(node
            .shared
            .dial_lan
            .as_ref()
            .unwrap()
            .known(b.id, Instant::now())
            .is_none());
    } else {
        assert!(node.shared.dial_lan.is_none());
    }
    node.shutdown();
}

#[tokio::test]
async fn connect_on_races_the_authenticated_direct_route() {
    wired_connect(true, false).await;
}

#[tokio::test]
async fn connect_off_uses_the_first_working_route() {
    wired_connect(false, false).await;
}

#[tokio::test]
async fn manual_preemption_restores_the_last_remaining_attempt() {
    wired_connect(true, true).await;
}

#[tokio::test]
async fn only_an_interrupted_extra_goes_to_the_back_of_the_line() {
    let [first, direct, fallback] = [endpoint(1), endpoint(2), endpoint(3)];
    for interrupted in [false, true] {
        let mut ordinary = Vec::new();
        let result = lan::race(
            &[first, direct, fallback],
            async { Some((direct, ())) },
            DEFAULT_DIAL_STAGGER,
            |addr, extra| {
                if extra.is_none() {
                    ordinary.push(addr);
                }
                async move {
                    if extra.is_some() && interrupted {
                        Err(lan::AttemptError::Preempted)
                    } else {
                        Err::<(), _>(lan::AttemptError::Failed)
                    }
                }
            },
        )
        .await;
        assert!(result.is_none());
        if interrupted {
            assert!(ordinary == [first, fallback, direct]);
        } else {
            assert!(ordinary == [first, fallback]);
        }
    }
}

#[test]
fn a_mapped_failure_removes_the_canonical_endpoint() {
    let peer = HostId::from_u128(1);
    let registry = lan::Registry::default();
    registry.authenticated(peer, endpoint(1), true, 0);
    registry.handshake_failed(
        peer,
        SocketAddr::from((Ipv4Addr::LOCALHOST.to_ipv6_mapped(), 1)),
    );
    assert!(registry.known(peer, Instant::now()).unwrap().is_empty());
}

#[tokio::test]
async fn silent_discovery_winner_loses_preference_until_reauthenticated() {
    let ((a, id_a, mem_a), (b, id_b, mem_b)) = two_member_setup();
    let peer = b.id;
    let (caller, mut events) = lan::TEST_SWITCH
        .scope(true, NetNode::start(local_net_config(a, id_a, mem_a)))
        .await
        .unwrap();
    let registry = caller.shared.dial_lan.as_ref().unwrap();
    let (listener, primary) = listeners().await;
    let stale = listener.local_addr().unwrap();
    let tunnel = primary.local_addr().unwrap();
    let other = HostId::from_u128(3);
    registry.authenticated(peer, stale, true, 0);
    registry.authenticated(peer, tunnel, true, 0);
    registry.authenticated(other, stale, true, 0);
    // Put the extra attempt far enough in the past for another eligible dial.
    let past = Instant::now() - Duration::from_secs(61);
    assert!(registry.reserve(peer, stale, past).is_some());
    caller.inject_discovered_peer(peer, vec![stale]);
    let (_silent, _) = timeout(Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let event = timeout(HANDSHAKE_TIMEOUT + Duration::from_secs(2), events.recv())
        .await
        .unwrap();
    assert!(
        matches!(event, Some(NetEvent::DialError { addr, unreachable: false, .. }) if addr == stale)
    );
    caller.inject_discovered_peer(peer, vec![stale]);
    assert!(registry
        .known(peer, past + Duration::from_secs(59))
        .is_none());
    let later = Instant::now();
    let candidates = [tunnel, stale];
    let route = lan::TestRoute {
        direct: stale,
        interrupt: None,
    };
    let dial = lan::connect(&caller.shared, peer, &candidates, false);
    assert!(lan::TEST_ROUTE
        .scope(route.clone(), dial)
        .await
        .is_some_and(|(addr, _)| addr == tunnel));
    assert!(registry.known(peer, later).unwrap() == [tunnel]);
    assert!(registry.known(other, later).unwrap() == [stale]);

    // A normal retry can still reach the endpoint and prove its identity.
    let (working, _rx) = NetNode::start(local_net_config(b, id_b, mem_b))
        .await
        .unwrap();
    let (stream, addr) = timeout(Duration::from_secs(3), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let shared = working.shared.clone();
    let permit = shared
        .inbound_handshake_sem
        .clone()
        .try_acquire_owned()
        .unwrap();
    let guard = shared.try_acquire_inbound_ip(addr.ip()).unwrap();
    assert!(
        handle_inbound_connection(shared, stream, addr, permit, guard)
            .await
            .is_ok()
    );
    let event = timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap();
    assert!(matches!(event, Some(NetEvent::PeerConnected { host, .. }) if host.id == peer));
    let known = registry.known(peer, Instant::now()).unwrap();
    assert!(lan::select(&known, &candidates, false, |addr| route.classify(addr)) == Some(stale));
    caller.shutdown();
    working.shutdown();
}

fn extra(
    seen: &[SocketAddr],
    candidates: &[SocketAddr],
    active: bool,
    kind: i64,
    same_source: bool,
) -> Option<SocketAddr> {
    lan::select(seen, candidates, active, |addr| {
        let local = addr == endpoint(2);
        let source = if local && !same_source {
            IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
        } else {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        };
        Some(crate::path::DialRoute::new(
            source,
            if local { kind } else { 3 },
            true,
        ))
    })
}

#[test]
fn authenticated_direct_route_only_on_the_next_disconnected_dial() {
    let (tunnel, direct, advertised) = (endpoint(1), endpoint(2), endpoint(3));
    let candidates = [tunnel, advertised, direct];
    let history = [direct, tunnel];
    assert!(extra(&history, &candidates, true, 2, false).is_none());
    assert!(extra(&[tunnel], &candidates, false, 2, false).is_none());
    assert!(extra(&history, &candidates[..2], false, 2, false).is_none());
    assert!(extra(&history, &[direct, tunnel], false, 2, false).is_none());
    assert!(extra(&history, &candidates, false, 2, true).is_none());
    for kind in [-1, 3, 4, 6, 7, 8] {
        assert!(extra(&history, &candidates, false, kind, false).is_none());
    }
    for kind in [1, 2, 5] {
        assert!(extra(&history, &candidates, false, kind, false) == Some(direct));
    }
}

async fn listeners() -> (TcpListener, TcpListener) {
    let first = TcpListener::bind(endpoint(0)).await.unwrap();
    let second = TcpListener::bind(endpoint(0)).await.unwrap();
    (first, second)
}

async fn dial(addrs: &[SocketAddr], direct: SocketAddr) -> Option<(SocketAddr, TcpStream)> {
    lan::race(
        addrs,
        async { Some((direct, ())) },
        DEFAULT_DIAL_STAGGER,
        |addr, _| lan::open(addr),
    )
    .await
}

// Complete both real loopback connects before reporting the preferred one.
// This makes the losing socket observable even on a very fast first poll.
async fn force_direct_winner(first: SocketAddr, direct: SocketAddr) -> TcpStream {
    let both = tokio::sync::Barrier::new(2);
    let addresses = [first, direct];
    let attempt = lan::race(
        &addresses,
        async { Some((direct, ())) },
        DEFAULT_DIAL_STAGGER,
        |addr, _| {
            let both = &both;
            async move {
                let socket = lan::open(addr).await.unwrap();
                both.wait().await;
                if addr == first {
                    std::future::pending::<()>().await;
                }
                Ok(socket)
            }
        },
    );
    let (selected, stream) = timeout(Duration::from_secs(2), attempt)
        .await
        .unwrap()
        .unwrap();
    assert!(selected == direct);
    stream
}

#[tokio::test]
async fn a_dead_preferred_endpoint_does_not_delay_a_working_first_choice() {
    let (working, dead) = listeners().await;
    let (first, direct) = (working.local_addr().unwrap(), dead.local_addr().unwrap());
    drop(dead);
    let began = Instant::now();
    let (selected, _socket) = dial(&[first, direct], direct).await.unwrap();
    assert!(selected == first);
    assert!(began.elapsed() < DIAL_CONNECT_TIMEOUT / 2);
}

#[tokio::test]
async fn the_loser_is_closed_before_the_handshake() {
    let (one, two) = listeners().await;
    let (first, direct) = (one.local_addr().unwrap(), two.local_addr().unwrap());
    let _winner = force_direct_winner(first, direct).await;
    let (mut socket, _) = timeout(Duration::from_secs(1), one.accept())
        .await
        .expect("the second route was never raced")
        .unwrap();
    let mut b = [0u8; 1];
    let result = timeout(Duration::from_secs(1), socket.read(&mut b))
        .await
        .expect("the losing connect remained open");
    assert!(
        matches!(result, Ok(0))
            || result.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
    );
}

#[tokio::test]
async fn a_silent_winner_costs_one_existing_handshake_timeout_then_all_fallbacks_remain() {
    async fn elapsed(silent_first: bool) -> Duration {
        let ((a, id_a, mem_a), (b, id_b, mem_b)) = two_member_setup();
        let (caller, _rx_a) = NetNode::start(local_net_config(a, id_a, mem_a))
            .await
            .unwrap();
        let peer = b.id;
        let (working, _rx_b) = NetNode::start(local_net_config(b, id_b, mem_b))
            .await
            .unwrap();
        let silent = TcpListener::bind(endpoint(0)).await.unwrap();
        let direct = silent.local_addr().unwrap();
        let first = working.local_addr();
        // Force the race outcome instead of depending on the scheduler.
        let mut remaining = vec![first, direct];
        let began = Instant::now();
        if silent_first {
            let stream = force_direct_winner(first, direct).await;
            let (_silent_receiver, _) = silent.accept().await.unwrap();
            let outcome =
                handle_outbound_connection(caller.shared.clone(), stream, direct, Some(peer)).await;
            assert!(matches!(outcome, Err(NetError::HandshakeFailed(_))));
            remaining.retain(|&a| a != direct);
        }
        let (selected, stream) = connect_first(&remaining, dial_stagger(None)).await.unwrap();
        assert!(selected == first);
        let result =
            handle_outbound_connection(caller.shared.clone(), stream, selected, Some(peer)).await;
        assert!(matches!(result, Ok(ConnectOutcome::Installed(id)) if id == peer));
        let elapsed = began.elapsed();
        caller.shutdown();
        working.shutdown();
        elapsed
    }
    let old = elapsed(false).await;
    let stalled = elapsed(true).await;
    println!("dial_ms {} {}", old.as_millis(), stalled.as_millis());
    assert!(stalled >= HANDSHAKE_TIMEOUT);
    assert!(stalled < old + HANDSHAKE_TIMEOUT + Duration::from_secs(2));
}

#[test]
fn history_is_bounded_and_never_supplies_an_absent_candidate() {
    let id = HostId::from_u128(1);
    let registry = lan::Registry::default();
    assert!(registry.known(id, Instant::now()).is_none());
    assert!(!lan::enabled(None));
    assert!(!lan::enabled(Some("off")));
    assert!(!lan::enabled(Some("unknown")));
    assert!(lan::enabled(Some("on")));
    for i in 1..=6 {
        registry.record(id, endpoint(i));
    }
    registry.record(id, endpoint(6));
    let known = registry.known(id, Instant::now()).unwrap();
    assert!(known == [endpoint(6), endpoint(5), endpoint(4), endpoint(3)]);
    assert!(registry
        .known(HostId::from_u128(2), Instant::now())
        .is_none());
    assert!(extra(&known, &[endpoint(6), endpoint(2)], false, 2, false).is_none());
    registry.retain(&HashSet::new());
    assert!(registry.known(id, Instant::now()).is_none());
}

#[tokio::test]
async fn authenticated_ports_cooldown_and_manual_exclusion() {
    let id = HostId::from_u128(1);
    let registry = lan::Registry::default();
    let now = Instant::now();
    registry.authenticated(id, endpoint(1), false, 0);
    assert!(registry.known(id, now).is_none());
    registry.authenticated(id, endpoint(1), false, 2);
    registry.authenticated(id, endpoint(3), true, 4);
    assert!(registry.known(id, now).unwrap() == [endpoint(3), endpoint(2)]);
    assert!(registry.reserve(id, endpoint(1), now).is_none());
    let manual = registry.manual().await;
    assert!(registry.reserve(id, endpoint(2), now).is_none());
    drop(manual);
    let race = registry.reserve(id, endpoint(2), now).unwrap();
    assert!(registry
        .reserve(id, endpoint(2), now + Duration::from_secs(65))
        .is_none());
    drop(race);
    assert!(registry.known(id, now + Duration::from_secs(59)).is_none());
    assert!(registry
        .reserve(id, endpoint(2), now + Duration::from_secs(59))
        .is_none());
    assert!(registry
        .reserve(id, endpoint(2), now + Duration::from_secs(60))
        .is_some());
    registry.forget(id);
    assert!(registry.known(id, now + Duration::from_secs(120)).is_none());
}

#[tokio::test]
async fn a_slow_lookup_or_unreachable_lan_never_delays_fallback() {
    let first = endpoint(1);
    let direct = endpoint(2);
    let fallback = endpoint(3);
    let endpoints = [first, direct, fallback];
    let plan = std::future::pending::<Option<(SocketAddr, ())>>();
    let winner = lan::race(&endpoints, plan, DEFAULT_DIAL_STAGGER, |a, _| async move {
        Ok(a)
    })
    .await;
    assert!(winner == Some((first, first)));
    let plan = async { Some((direct, ())) };
    let winner = lan::race(&endpoints, plan, DEFAULT_DIAL_STAGGER, |a, _| async move {
        Ok(a)
    })
    .await;
    assert!(winner == Some((direct, direct)));
    let plan = async { Some((direct, ())) };
    let winner = lan::race(&endpoints, plan, DEFAULT_DIAL_STAGGER, |a, _| async move {
        if a == direct {
            std::future::pending().await
        } else {
            (a == fallback)
                .then_some(a)
                .ok_or(lan::AttemptError::Failed)
        }
    })
    .await;
    assert!(winner == Some((fallback, fallback)));
}

#[tokio::test]
async fn cancelling_the_race_drops_every_open_socket() {
    let (one, two) = listeners().await;
    let (first, direct) = (one.local_addr().unwrap(), two.local_addr().unwrap());
    let endpoints = [first, direct];
    let mut attempt = Box::pin(lan::race(
        &endpoints,
        async { Some((direct, ())) },
        DEFAULT_DIAL_STAGGER,
        |addr, _| async move {
            let client = TcpStream::connect(addr).await.unwrap();
            std::future::pending::<()>().await;
            Ok(client)
        },
    ));
    let (mut left, mut right) = tokio::select! {
        _ = &mut attempt => panic!("unexpected winner"),
        sockets = async { (one.accept().await.unwrap().0, two.accept().await.unwrap().0) } => sockets,
        _ = tokio::time::sleep(Duration::from_secs(2)) => panic!("missing connection"),
    };
    drop(attempt);
    for socket in [&mut left, &mut right] {
        let mut byte = [0u8; 1];
        let eof = timeout(Duration::from_secs(1), socket.read(&mut byte))
            .await
            .unwrap();
        assert!(
            matches!(eof, Ok(0))
                || eof.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset)
        );
    }
}
