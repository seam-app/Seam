//! Two real nodes on loopback with a second path between them: a forwarder that stands in for
//! "the other interface". Simulated; nothing here proves how an operating system routes.

use super::*;
use crate::multipath::MultipathConfig;
use std::net::UdpSocket;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// A UDP address that passes datagrams between two nodes, once it is told who they are.
struct SecondPath {
    addr: SocketAddr,
    ends: Arc<Mutex<Option<(SocketAddr, SocketAddr)>>>,
    forwarded: Arc<AtomicU64>,
    /// Every datagram that went through, as a listener on that network would have it.
    captured: Arc<Mutex<Vec<Vec<u8>>>>,
    stop: Arc<AtomicBool>,
}

impl SecondPath {
    fn start() -> Self {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_millis(20))).unwrap();
        let addr = socket.local_addr().unwrap();
        let ends = Arc::new(Mutex::new(None::<(SocketAddr, SocketAddr)>));
        let forwarded = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_c = captured.clone();
        let (ends_c, forwarded_c, stop_c) = (ends.clone(), forwarded.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop_c.load(Ordering::Acquire) {
                let Ok((len, src)) = socket.recv_from(&mut buf) else { continue };
                let Some((a, b)) = *ends_c.lock().unwrap() else { continue };
                let dst = if src == a {
                    b
                } else if src == b {
                    a
                } else {
                    continue;
                };
                let _ = socket.send_to(&buf[..len], dst);
                captured_c.lock().unwrap().push(buf[..len].to_vec());
                forwarded_c.fetch_add(1, Ordering::Relaxed);
            }
        });
        Self { addr, ends, forwarded, captured, stop }
    }

    fn join(&self, a: SocketAddr, b: SocketAddr) {
        *self.ends.lock().unwrap() = Some((a, b));
    }
}

impl Drop for SecondPath {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

struct Pair {
    node_a: NetNode,
    node_b: NetNode,
    a_to_b: PeerHandle,
    path: SecondPath,
    /// Everything B's input handler was given, in order.
    seen: Arc<Mutex<Vec<NetInputEvent>>>,
}

/// A sends, B receives. `drop_first_path` drops every motion datagram A sends over the
/// address the connection was made to.
async fn pair(n: u128, a_on: bool, b_on: bool, drop_first_path: bool) -> Pair {
    let secret = SpaceSecret::from_code("F4LLB-4CK01").unwrap();
    let host_a = test_host(n, "PathsA", Os::MacOs);
    let host_b = test_host(n + 1, "PathsB", Os::Windows);
    let id_a = NodeIdentity::generate();
    let id_b = NodeIdentity::generate();
    let (mem_a, mem_b) = test_pair_memberships(&host_a, &id_a, &host_b, &id_b, &secret);
    let path = SecondPath::start();

    let mut cfg_a = loopback_config(host_a, id_a, mem_a);
    cfg_a.udp_fault.multipath = MultipathConfig { enabled: Some(a_on), announce: Some(path.addr) };
    if drop_first_path {
        cfg_a.udp_fault.drop_percent = 100;
        cfg_a.udp_fault.seed = 5;
    }
    let mut cfg_b = loopback_config(host_b, id_b, mem_b);
    cfg_b.udp_fault.multipath = MultipathConfig { enabled: Some(b_on), announce: Some(path.addr) };

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_c = seen.clone();
    let (node_a, mut rx_a) = NetNode::start_with_input_handler(cfg_a, |_, _| {}).await.unwrap();
    let (node_b, mut rx_b) = NetNode::start_with_input_handler(cfg_b, move |_, ev| {
        // (Keepalive timings are not input.)
        if !matches!(ev, NetInputEvent::Connected { .. } | NetInputEvent::LinkDelay { .. }) {
            seen_c.lock().unwrap().push(ev);
        }
    })
    .await
    .unwrap();
    path.join(node_a.udp_local_addr(), node_b.udp_local_addr());

    node_a.connect_manual(node_b.local_addr());
    let (_, a_to_b) = wait_for_peer_connected(&mut rx_a).await;
    let _ = wait_for_peer_connected(&mut rx_b).await;
    let deadline = Instant::now() + Duration::from_secs(2);
    while !a_to_b.is_udp_active() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(a_to_b.is_udp_active());
    Pair { node_a, node_b, a_to_b, path, seen }
}

async fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn motions(seen: &Mutex<Vec<NetInputEvent>>) -> Vec<Motion> {
    seen.lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            NetInputEvent::Motion(m) => Some(*m),
            _ => None,
        })
        .collect()
}

fn messages(seen: &Mutex<Vec<NetInputEvent>>) -> Vec<Message> {
    seen.lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            NetInputEvent::Message(m) => Some(m.clone()),
            _ => None,
        })
        .collect()
}

async fn send_motion(pair: &Pair, count: u64) {
    for seq in 1..=count {
        pair.a_to_b
            .send_motion(Motion { epoch: 1, seq, cum_dx: seq as f64, cum_dy: 0.0 })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

fn key(n: u16) -> Message {
    Message::Key {
        epoch: 1,
        motion_seq: 0,
        cum_dx: 0.0,
        cum_dy: 0.0,
        usage: 4 + n % 26,
        down: n.is_multiple_of(2),
        hops: 0,
    }
}

#[tokio::test]
async fn motion_arrives_over_the_second_path_when_the_first_carries_none() {
    // Control: the same loss without multipath, and nothing gets through.
    let off = pair(9100, false, false, true).await;
    send_motion(&off, 40).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(motions(&off.seen).is_empty(), "the first path drops all motion in this test");
    assert_eq!((off.a_to_b.live_paths(), off.a_to_b.path_tx_counters()), (0, (0, 0)));
    assert_eq!(off.path.forwarded.load(Ordering::Relaxed), 0);
    off.node_a.shutdown();
    off.node_b.shutdown();

    let on = pair(9110, true, true, true).await;
    wait_until("the second path to answer", || on.a_to_b.live_paths() == 1).await;
    send_motion(&on, 40).await;
    wait_until("motion over the second path", || {
        motions(&on.seen).last().is_some_and(|m| m.seq == 40)
    })
    .await;
    // Each sample once, in order: the copies carry one sequence number.
    let seqs: Vec<u64> = motions(&on.seen).iter().map(|m| m.seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "{seqs:?}");
    assert!(on.a_to_b.path_tx_counters().0 >= 40);
    on.node_a.shutdown();
    on.node_b.shutdown();
}

#[tokio::test]
async fn copies_over_two_working_paths_are_applied_once() {
    let both = pair(9120, true, true, false).await;
    wait_until("the second path to answer", || both.a_to_b.live_paths() == 1).await;
    send_motion(&both, 200).await;
    wait_until("the last sample", || motions(&both.seen).last().is_some_and(|m| m.seq == 200)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let seqs: Vec<u64> = motions(&both.seen).iter().map(|m| m.seq).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "a copy was applied twice: {seqs:?}");
    both.node_a.shutdown();
    both.node_b.shutdown();
}

#[tokio::test]
async fn keys_arrive_once_and_in_order_over_stream_and_datagrams() {
    let both = pair(9130, true, true, false).await;
    wait_until("the second path to answer", || both.a_to_b.live_paths() == 1).await;
    let (_, bytes_before) = both.a_to_b.path_tx_counters();
    let mut sent = Vec::new();
    for n in 0..400u16 {
        // A focus message now and then: no key may overtake it.
        if n % 37 == 5 {
            let focus = Message::Focus {
                host: Uuid::from_u128(9130),
                epoch: u64::from(n),
                driver: Uuid::from_u128(9130),
            };
            both.a_to_b.send(focus.clone()).unwrap();
            sent.push(focus);
        }
        let msg = key(n);
        both.a_to_b.send(msg.clone()).unwrap();
        sent.push(msg);
        if n % 8 == 7 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    wait_until("every message", || messages(&both.seen).len() >= sent.len()).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(messages(&both.seen), sent);
    assert!(
        both.a_to_b.path_tx_counters().1 > bytes_before + 400 * 40,
        "key datagrams were sent over the second path"
    );
    both.node_a.shutdown();
    both.node_b.shutdown();
}

#[tokio::test]
async fn a_peer_without_the_switch_gets_no_copies_and_loses_nothing() {
    // The sender has it on, the receiver stands for an older version: it ignores the offer,
    // never answers a probe, and so is never sent anything twice.
    for (a_on, b_on) in [(true, false), (false, true)] {
        let mixed = pair(9140 + u128::from(a_on) * 10, a_on, b_on, false).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(mixed.a_to_b.live_paths(), 0);
        send_motion(&mixed, 50).await;
        let mut sent = Vec::new();
        for n in 0..100u16 {
            let msg = key(n);
            mixed.a_to_b.send(msg.clone()).unwrap();
            sent.push(msg);
        }
        wait_until("every key", || messages(&mixed.seen).len() >= sent.len()).await;
        wait_until("the last sample", || {
            motions(&mixed.seen).last().is_some_and(|m| m.seq == 50)
        })
        .await;
        assert_eq!(messages(&mixed.seen), sent);
        // A probe goes only to an address the peer offered; none was accepted here.
        assert_eq!(mixed.a_to_b.live_paths(), 0);
        // Nothing but the hello ever went to it, and it counted no gap in the numbering.
        assert_eq!(mixed.a_to_b.path_tx_counters(), (0, 0));
        assert_eq!(lost(&mixed.node_b), 0);
        mixed.node_a.shutdown();
        mixed.node_b.shutdown();
    }
}

#[tokio::test]
async fn a_path_that_stops_answering_is_dropped_and_input_goes_on() {
    let both = pair(9160, true, true, false).await;
    wait_until("the second path to answer", || both.a_to_b.live_paths() == 1).await;
    // The cable is pulled.
    both.path.stop.store(true, Ordering::Release);
    wait_until("the path to be dropped", || both.a_to_b.live_paths() == 0).await;
    send_motion(&both, 30).await;
    both.a_to_b.send(key(0)).unwrap();
    wait_until("input over the first path", || {
        motions(&both.seen).last().is_some_and(|m| m.seq == 30) && messages(&both.seen).len() == 1
    })
    .await;
    both.node_a.shutdown();
    both.node_b.shutdown();
}

fn lost(node: &NetNode) -> u64 {
    node.take_link_telemetry().peers.iter().map(|p| p.udp_lost_packets_total).sum()
}

#[tokio::test]
async fn an_offered_address_that_never_answers_costs_no_input() {
    let both = pair(9170, true, true, false).await;
    // Nobody is behind the offered address: probes go there and vanish.
    *both.path.ends.lock().unwrap() = None;
    send_motion(&both, 400).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    send_motion(&both, 100).await;
    wait_until("the last sample", || motions(&both.seen).last().is_some_and(|m| m.seq == 100)).await;
    assert_eq!(both.a_to_b.live_paths(), 0);
    // Probes have their own numbering: the ones that vanished are not lost input.
    assert_eq!((lost(&both.node_a), lost(&both.node_b)), (0, 0));
    both.node_a.shutdown();
    both.node_b.shutdown();
}

#[tokio::test]
async fn a_path_that_appears_later_is_picked_up_and_used() {
    let both = pair(9180, true, true, false).await;
    // No cable yet: the offered address leads nowhere.
    *both.path.ends.lock().unwrap() = None;
    wait_until("no further path", || both.a_to_b.live_paths() == 0).await;
    send_motion(&both, 20).await;
    wait_until("input over the first path", || {
        motions(&both.seen).last().is_some_and(|m| m.seq == 20)
    })
    .await;
    let (copies_before, _) = both.a_to_b.path_tx_counters();

    // The cable goes in while the connection is up.
    both.path.join(both.node_a.udp_local_addr(), both.node_b.udp_local_addr());
    wait_until("the new path to answer", || both.a_to_b.live_paths() == 1).await;
    let forwarded_before = both.path.forwarded.load(Ordering::Relaxed);
    for seq in 21..=60 {
        both.a_to_b.send_motion(Motion { epoch: 1, seq, cum_dx: seq as f64, cum_dy: 0.0 }).unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    wait_until("the last sample", || motions(&both.seen).last().is_some_and(|m| m.seq == 60)).await;
    assert!(both.a_to_b.path_tx_counters().0 >= copies_before + 40);
    assert!(both.path.forwarded.load(Ordering::Relaxed) >= forwarded_before + 40);
    both.node_a.shutdown();
    both.node_b.shutdown();
}

/// The hand-off echo and its capability beacon (`seam_core::handoff_echo_beacon`) travel as a
/// `Motion` on the control stream. With multipath on they must pass the key lane untouched:
/// each arrives once, the keys around them stay exact and in order, and the window that
/// removes the copies of motion datagrams never sees them, even when their sequence number
/// was already used by a datagram.
#[tokio::test]
async fn a_motion_on_the_control_stream_arrives_once_beside_copied_datagrams() {
    let both = pair(9190, true, true, false).await;
    wait_until("the second path to answer", || both.a_to_b.live_paths() == 1).await;
    // The beacon, as the engine sends it when a peer connects.
    let beacon = Motion { epoch: 0, seq: 0, cum_dx: 1.0, cum_dy: 0.0 };
    both.a_to_b.send(Message::Motion(beacon)).unwrap();
    send_motion(&both, 40).await;
    wait_until("the last sample", || motions(&both.seen).iter().any(|m| m.seq == 40)).await;

    // An echo for an epoch that has ended: its number (5) is long behind the newest datagram
    // of that epoch. Keys before and after it, and the grant it follows.
    let echo = Motion { epoch: 1, seq: 5, cum_dx: -77.0, cum_dy: 3.0 };
    let grant = Message::Focus {
        host: Uuid::from_u128(9190),
        epoch: 2,
        driver: Uuid::from_u128(9190),
    };
    let mut sent = Vec::new();
    for n in 0..20u16 {
        both.a_to_b.send(key(n)).unwrap();
        sent.push(key(n));
    }
    both.a_to_b.send(grant.clone()).unwrap();
    sent.push(grant);
    both.a_to_b.send(Message::Motion(echo)).unwrap();
    for n in 20..60u16 {
        both.a_to_b.send(key(n)).unwrap();
        sent.push(key(n));
        if n % 8 == 7 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    wait_until("every message", || messages(&both.seen).len() >= sent.len()).await;
    wait_until("the echo", || motions(&both.seen).contains(&echo)).await;
    tokio::time::sleep(Duration::from_millis(150)).await;

    assert_eq!(messages(&both.seen), sent, "keys and the grant: once each, in order");
    let seen = motions(&both.seen);
    assert_eq!(seen.iter().filter(|m| **m == beacon).count(), 1, "the beacon, once");
    assert_eq!(seen.iter().filter(|m| **m == echo).count(), 1, "the echo, once");
    // The datagrams: each number once (the copy over the second path was dropped).
    let datagrams: Vec<u64> =
        seen.iter().filter(|m| **m != beacon && **m != echo).map(|m| m.seq).collect();
    assert!(datagrams.windows(2).all(|w| w[0] < w[1]), "{datagrams:?}");
    // The echo is never ahead of its grant: both are on the stream.
    let all = both.seen.lock().unwrap();
    let at = |want: &dyn Fn(&NetInputEvent) -> bool| all.iter().position(want).unwrap();
    let grant_at = at(&|ev| matches!(ev, NetInputEvent::Message(Message::Focus { epoch: 2, .. })));
    let echo_at = at(&|ev| matches!(ev, NetInputEvent::Motion(m) if *m == echo));
    assert!(grant_at < echo_at);
    drop(all);
    assert!(both.a_to_b.path_tx_counters().0 >= 40, "copies did travel over the second path");
    both.node_a.shutdown();
    both.node_b.shutdown();
}

/// Security review, question 2: someone without the keys who hears one of the paths sends
/// what it heard again from an address of its own, and the same with bits changed. The replay
/// window is one per lane and peer, not one per path, so nothing is applied a second time; a
/// datagram that fails the key check changes nothing; nothing is sent back to the stranger;
/// and input keeps going where it went.
#[tokio::test]
async fn captured_datagrams_sent_again_from_another_address_do_nothing() {
    let both = pair(9180, true, true, false).await;
    wait_until("the second path to answer", || both.a_to_b.live_paths() == 1).await;
    send_motion(&both, 60).await;
    let mut sent = Vec::new();
    for n in 0..40u16 {
        let msg = key(n);
        both.a_to_b.send(msg.clone()).unwrap();
        sent.push(msg);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    wait_until("motion and keys", || {
        motions(&both.seen).last().is_some_and(|m| m.seq == 60)
            && messages(&both.seen).len() == sent.len()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let before = both.seen.lock().unwrap().len();

    let stranger = UdpSocket::bind("127.0.0.1:0").unwrap();
    stranger.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let captured = both.path.captured.lock().unwrap().clone();
    assert!(captured.len() > 100, "the listener heard motion, keys and probes: {}", captured.len());
    for target in [both.node_b.udp_local_addr(), both.node_a.udp_local_addr()] {
        for datagram in &captured {
            stranger.send_to(datagram, target).unwrap();
            // The same with one bit of the body changed, and with the next sequence number.
            let mut forged = datagram.clone();
            let last = forged.len() - 1;
            forged[last] ^= 1;
            stranger.send_to(&forged, target).unwrap();
            let mut renumbered = datagram.clone();
            renumbered[5] = renumbered[5].wrapping_add(200);
            stranger.send_to(&renumbered, target).unwrap();
        }
    }
    let mut buf = [0u8; 2048];
    assert!(stranger.recv_from(&mut buf).is_err(), "something was sent back to the stranger");
    assert_eq!(both.seen.lock().unwrap().len(), before, "a replayed datagram was applied");

    // Both nodes still talk to each other, not to the stranger.
    for seq in 61..=80 {
        both.a_to_b
            .send_motion(Motion { epoch: 1, seq, cum_dx: seq as f64, cum_dy: 0.0 })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    let msg = key(41);
    both.a_to_b.send(msg.clone()).unwrap();
    sent.push(msg);
    wait_until("input after the replay", || {
        motions(&both.seen).last().is_some_and(|m| m.seq == 80) && messages(&both.seen) == sent
    })
    .await;
    assert!(both.a_to_b.is_udp_active() && both.a_to_b.live_paths() == 1);
    assert!(stranger.recv_from(&mut buf).is_err(), "traffic was redirected to the stranger");
    both.node_a.shutdown();
    both.node_b.shutdown();
}
