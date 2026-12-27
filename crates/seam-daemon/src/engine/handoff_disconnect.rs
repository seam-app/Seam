//! The input queue is stepped by hand. No sockets, native devices or timer races.
use super::*;
use crate::mock::{InjectedEvent, MockHandle, MockPlatform};
use seam_proto::{keymap::hid, Button};

const LOCAL: HostId = HostId::from_u128(1);
const PEER: HostId = HostId::from_u128(2);
const MOD: u16 = hid::KEY_LEFT_SHIFT;

struct Rig {
    engine: Engine,
    mock: MockHandle,
    receiver: ReceiverTracker,
    replay: motion_replay::MotionReplay,
    _dir: tempfile::TempDir,
}

impl Rig {
    fn new() -> Self {
        Self::with_id(LOCAL)
    }

    fn with_id(id: HostId) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let display = DisplayInfo {
            id: 1,
            name: String::new(),
            local_x: 0,
            local_y: 0,
            width: 800,
            height: 600,
            scale: 1.0,
            primary: true,
        };
        let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![display]);
        let opts = EngineStartOptions {
            enable_mdns: false,
            host_id: Some(id),
            host_name: Some("test".into()),
            stepped: Some(Arc::new(AtomicU64::new(10_000))),
            ..Default::default()
        };
        let engine = Engine::start_with_backend(dir.path().to_owned(), backend, opts).unwrap();
        let _ = engine.shared.hot.lock().unwrap().session.enter_space_as_creator();
        let mut rig = Self {
            engine,
            mock,
            receiver: ReceiverTracker::default(),
            replay: motion_replay::MotionReplay::new(None),
            _dir: dir,
        };
        rig.connect(PEER, 1);
        rig
    }

    fn job(&mut self, job: InjectJob) {
        enqueue_inject(&self.engine.shared.inject_tx, job);
        self.drain();
    }

    fn drain(&mut self) {
        while let Ok(job) = self.engine.stepped_jobs.as_ref().unwrap().try_recv() {
            assert!(run_inject_job(&self.engine.shared, &mut self.receiver, &mut self.replay, true, job));
        }
    }

    fn message(&mut self, message: Message) {
        self.job(InjectJob::Message { from: PEER, message, receipt: None });
    }

    fn connect(&mut self, peer_id: HostId, conn: u64) -> seam_net::UnconnectedPeer {
        let (sender, far) = PeerHandle::unconnected(peer_id, conn, Os::Windows);
        self.job(InjectJob::PeerConnected { peer_id, os: Os::Windows, sender });
        let message = Message::Availability { serial: 1, status: InputAvailability::Available, fence: None };
        self.job(InjectJob::Message { from: peer_id, message, receipt: None });
        far
    }

    fn focus(&self) -> FocusState {
        self.engine.shared.hot.lock().unwrap().session.focus()
    }

    fn hold(&mut self, hops: u8, down: bool) {
        self.hold_at(self.focus().epoch, hops, down);
    }

    fn hold_at(&mut self, epoch: u64, hops: u8, down: bool) {
        self.hold_from(PEER, epoch, hops, down);
    }

    fn hold_from(&mut self, from: HostId, epoch: u64, hops: u8, down: bool) {
        for message in [
            Message::Key { epoch, motion_seq: 0, cum_dx: 0., cum_dy: 0., usage: MOD, down, hops },
            Message::MouseButton {
                epoch,
                motion_seq: 0,
                cum_dx: 0.,
                cum_dy: 0.,
                button: Button::Left,
                down,
                hops,
            },
        ] {
            self.job(InjectJob::Message { from, message, receipt: None });
        }
    }

    fn repeat(&mut self, hops: u8) {
        self.message(Message::KeyRepeat {
            epoch: self.focus().epoch,
            motion_seq: 0,
            cum_dx: 0.,
            cum_dy: 0.,
            usage: MOD,
            hops,
        });
    }

    fn chord(&self) {
        for usage in [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, MOD, hid::KEY_ESCAPE] {
            self.mock.emit(CapturedEvent::Key { usage, down: true });
        }
    }

    #[track_caller]
    fn check(&self, expected: &[bool]) {
        let (keys, buttons) = self.edges();
        assert_eq!((keys.as_slice(), buttons.as_slice()), (expected, expected));
    }

    fn edges(&self) -> (Vec<bool>, Vec<bool>) {
        let mut keys = vec![];
        let mut buttons = vec![];
        for ev in self.mock.injected() {
            match ev {
                InjectedEvent::Key { usage: MOD, down } => keys.push(down),
                InjectedEvent::Button { button: Button::Left, down } => buttons.push(down),
                _ => {}
            }
        }
        (keys, buttons)
    }
}

// Feed the relay's real outbound key and button messages into a second stepped
// engine. The recipient's mock records actual injected edges, including any
// release missing from the stream.
struct Recipient {
    rig: Rig,
    link: seam_net::UnconnectedPeer,
    from: HostId,
}

impl Recipient {
    fn focus(relay: &mut Rig, id: u128) -> Self {
        let host = HostId::from_u128(id);
        let link = relay.connect(host, id as u64);
        let mut rig = Rig::with_id(host);
        let from = relay.engine.shared.hot.lock().unwrap().session.local_host();
        rig.connect(from, 2);
        let epoch = relay.focus().epoch + 1;
        for node in [relay, &mut rig] {
            node.message(Message::Focus { driver: PEER, host, epoch });
            assert_eq!(node.focus().host, host);
            assert_eq!(node.focus().epoch, epoch);
        }
        Self { rig, link, from }
    }

    fn disconnect(&mut self, relay: &mut Rig) {
        let peer_id = self.rig.engine.shared.hot.lock().unwrap().session.local_host();
        relay.job(InjectJob::PeerConnectionLost { peer_id });
        self.rig.job(InjectJob::PeerConnectionLost { peer_id: self.from });
    }

    #[track_caller]
    fn assert_no_input(&mut self) {
        assert!(!std::iter::from_fn(|| self.link.next_message()).any(|m| matches!(
            m,
            Message::Key { .. } | Message::KeyRepeat { .. } | Message::MouseButton { .. }
        )));
    }

    fn deliver(&mut self) {
        while let Some(message) = self.link.next_message() {
            if matches!(
                message,
                Message::Key { .. } | Message::MouseButton { .. } | Message::KeyRepeat { .. }
            ) {
                self.rig.job(InjectJob::Message { from: self.from, message, receipt: None });
            }
        }
    }
}

#[test]
fn lease_expiry_releases_forwarded_inputs_on_the_live_link() {
    for path in [0, 1] {
        let mut b = Rig::new();
        let mut c = Recipient::focus(&mut b, 3);
        b.hold(path, true);
        c.deliver();
        c.rig.check(&[true]);
        availability::end_lease(&b.engine.shared, HostId::from_u128(3));
        b.drain();
        c.deliver();
        c.rig.check(&[true, false]);
        b.hold_at(0, path, false);
        c.assert_no_input();
        b.check(&[]);
        renew_focus(&mut b, &mut c, HostId::from_u128(3));
        b.hold(path, true);
        b.hold(path, false);
        c.deliver();
        c.rig.check(&[true, false, true, false]);
    }
}

fn renew_focus(b: &mut Rig, c: &mut Recipient, host: HostId) {
    let message = Message::Availability { serial: 3, status: InputAvailability::Available, fence: None };
    b.job(InjectJob::Message { from: host, message, receipt: None });
    let epoch = b.focus().epoch.max(c.rig.focus().epoch) + 1;
    for node in [b, &mut c.rig] {
        node.message(Message::Focus { driver: PEER, host, epoch });
        assert_eq!(node.focus().host, host);
        assert_eq!(node.focus().epoch, epoch);
    }
}

#[test]
fn lease_renewal_accepts_fresh_presses_without_reconnecting() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    let host = HostId::from_u128(3);
    availability::end_lease(&b.engine.shared, host);
    b.drain();
    renew_focus(&mut b, &mut c, host);
    assert_eq!(b.engine.shared.hot.lock().unwrap().peer_routes[&host].1.conn_id(), 3);
    b.hold(0, true);
    c.deliver();
    c.rig.check(&[true]);
    b.hold(0, false);
    c.deliver();
    c.rig.check(&[true, false]);
}

#[test]
fn explicit_unavailability_releases_at_the_recipient_and_allows_recovery() {
    for (reason, status) in [
        (InputBlock::Permission, InputAvailability::Unavailable),
        (InputBlock::Display, InputAvailability::Asleep),
    ] {
        let mut b = Rig::new();
        let mut c = Recipient::focus(&mut b, 3);
        let host = HostId::from_u128(3);
        b.hold(0, true);
        c.deliver();
        availability::set_block(&c.rig.engine.shared, reason, true);
        c.rig.drain();
        c.rig.check(&[true, false]);
        let message = Message::Availability { serial: 2, status, fence: None };
        b.job(InjectJob::Message { from: host, message, receipt: None });
        b.hold_at(0, 0, false);
        c.assert_no_input();
        availability::set_block(&c.rig.engine.shared, reason, false);
        c.rig.drain();
        renew_focus(&mut b, &mut c, host);
        b.hold(0, true);
        b.hold(0, false);
        c.deliver();
        c.rig.check(&[true, false, true, false]);
    }
}

#[test]
fn lease_expiry_keeps_the_other_destination_held() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    b.hold(0, true);
    c.deliver();
    let mut d = Recipient::focus(&mut b, 4);
    b.hold(1, true);
    d.deliver();
    availability::end_lease(&b.engine.shared, HostId::from_u128(3));
    b.drain();
    c.deliver();
    c.rig.check(&[true, false]);
    b.hold_at(0, 0, false);
    d.assert_no_input();
    d.rig.check(&[true]);
    b.hold(1, false);
    d.deliver();
    d.rig.check(&[true, false]);
}

#[test]
fn lease_expiry_of_the_source_releases_its_forwarded_inputs() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    b.hold(1, true);
    c.deliver();
    availability::end_lease(&b.engine.shared, PEER);
    b.drain();
    c.deliver();
    c.rig.check(&[true, false]);
}

#[test]
fn lease_renewal_overtaking_cleanup_does_not_release_the_new_hold() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    let host = HostId::from_u128(3);
    b.hold(1, true);
    c.deliver();
    availability::end_lease(&b.engine.shared, host);
    let pending: Vec<_> = b.engine.stepped_jobs.as_ref().unwrap().try_iter().collect();
    renew_focus(&mut b, &mut c, host);
    c.deliver();
    c.rig.check(&[true, false]);
    b.hold(0, true);
    c.deliver();
    c.rig.check(&[true, false, true]);
    for job in pending {
        b.job(job);
    }
    b.hold_at(0, 1, false);
    c.assert_no_input();
    b.hold(0, false);
    c.deliver();
    c.rig.check(&[true, false, true, false]);
}

#[test]
fn lease_source_late_up_does_not_release_the_fresh_path() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    b.hold(1, true);
    c.deliver();
    availability::end_lease(&b.engine.shared, PEER);
    b.drain();
    c.deliver();
    c.rig.check(&[true, false]);
    b.message(Message::Availability { serial: 2, status: InputAvailability::Available, fence: None });
    renew_focus(&mut b, &mut c, HostId::from_u128(3));
    b.hold(0, true);
    c.deliver();
    c.rig.check(&[true, false, true]);
    b.hold_at(0, 1, false);
    c.assert_no_input();
    b.hold(0, false);
    c.deliver();
    c.rig.check(&[true, false, true, false]);
}

#[test]
fn lease_local_source_expiry_preserves_late_up_protection() {
    let mut b = Rig::new();
    b.hold(1, true);
    availability::end_lease(&b.engine.shared, PEER);
    b.drain();
    b.check(&[true, false]);
    b.message(Message::Availability { serial: 2, status: InputAvailability::Available, fence: None });
    b.hold(0, true);
    b.hold_at(0, 1, false);
    b.check(&[true, false, true]);
    b.hold(0, false);
    b.check(&[true, false, true, false]);
}

#[test]
fn lease_expiry_queued_before_replacement_cannot_retire_the_new_link() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    let host = HostId::from_u128(3);
    availability::end_lease(&b.engine.shared, host);
    // The control task can pause after marking the lease expired, before
    // enqueueing its cleanup. Let the ordered replacement run in between.
    let pending: Vec<_> = b.engine.stepped_jobs.as_ref().unwrap().try_iter().collect();
    assert!(!pending.is_empty());
    c.disconnect(&mut b);
    c.link = b.connect(host, 4);
    c.rig.connect(LOCAL, 3);
    renew_focus(&mut b, &mut c, host);
    b.hold(0, true);
    c.deliver();
    c.rig.check(&[true]);
    for job in pending {
        b.job(job);
    }
    c.assert_no_input();
    b.hold(0, false);
    c.deliver();
    c.rig.check(&[true, false]);
}

#[test]
fn recheck_replacement_route_published_ahead_of_queued_loss() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    let host = HostId::from_u128(3);
    let epoch = b.focus().epoch;
    assert_eq!(epoch, 2);
    let (sender, far) = PeerHandle::unconnected(host, 4, Os::Windows);
    c.rig.job(InjectJob::PeerConnectionLost { peer_id: LOCAL });
    c.rig.connect(LOCAL, 4);
    c.link = far;
    let press = |down| InjectJob::Message {
        from: PEER,
        message: Message::MouseButton {
            epoch: if down { epoch } else { 0 },
            motion_seq: 0,
            cum_dx: 0.,
            cum_dy: 0.,
            button: Button::Left,
            down,
            hops: 0,
        },
        receipt: None,
    };
    for job in [
        press(true),
        InjectJob::PeerConnectionLost { peer_id: host },
        InjectJob::PeerConnected { peer_id: host, os: Os::Windows, sender: sender.clone() },
        press(false),
    ] {
        enqueue_inject(&b.engine.shared.inject_tx, job);
    }
    // The control task can process PeerConnected while the inject thread
    // still has all four jobs pending, in their original FIFO order.
    b.engine.shared.hot.lock().unwrap().connect_route(host, Os::Windows, sender);
    b.drain();
    c.deliver();
    let buttons: Vec<_> = c
        .rig
        .mock
        .injected()
        .into_iter()
        .filter_map(|ev| match ev {
            InjectedEvent::Button { button: Button::Left, down } => Some(down),
            _ => None,
        })
        .collect();
    assert_eq!(buttons, [true, false]);
}

#[test]
fn recheck_early_replacement_keeps_only_the_new_links_holds() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    let host = HostId::from_u128(3);
    b.hold(0, true);
    c.deliver();
    c.rig.check(&[true]);
    c.rig.job(InjectJob::PeerConnectionLost { peer_id: LOCAL });
    c.rig.connect(LOCAL, 4);
    let (sender, far) = PeerHandle::unconnected(host, 4, Os::Windows);
    c.link = far;
    b.engine.shared.hot.lock().unwrap().connect_route(host, Os::Windows, sender.clone());
    b.hold(1, true);
    c.deliver();
    c.rig.check(&[true, false, true]);
    b.job(InjectJob::PeerConnectionLost { peer_id: host });
    b.job(InjectJob::PeerConnected { peer_id: host, os: Os::Windows, sender });
    b.hold_at(0, 0, false);
    c.assert_no_input();
    b.hold_at(0, 1, false);
    c.deliver();
    c.rig.check(&[true, false, true, false]);
}

fn forward_inputs(link: &mut seam_net::UnconnectedPeer, from: HostId, to: &mut Rig) -> usize {
    let mut n = 0;
    while let Some(message) = link.next_message() {
        if matches!(message, Message::Key { .. } | Message::MouseButton { .. }) {
            to.job(InjectJob::Message { from, message, receipt: None });
            n += 1;
        }
    }
    n
}

fn transient_cycle(epochs: [u64; 3], captured: bool) {
    observe_cycle(epochs, captured, [20, 21, 22], false);
}

fn observe_cycle(epochs: [u64; 3], captured: bool, source_ids: [u128; 3], post_only: bool) {
    let ids = [10, 11, 12].map(HostId::from_u128);
    let sources = source_ids.map(HostId::from_u128);
    let mut nodes = ids.map(Rig::with_id);
    let mut links = Vec::new();
    let mut hands = Vec::new();
    for i in 0..3 {
        let host = ids[(i + 1) % 3];
        links.push(nodes[i].connect(host, 2));
        nodes[i].connect(ids[(i + 2) % 3], 3);
        if sources[i] != ids[(i + 2) % 3] {
            nodes[i].connect(sources[i], 4);
        }
        nodes[i].message(Message::Focus { driver: PEER, host, epoch: epochs[i] });
        assert_eq!(nodes[i].focus().host, host);
        if captured {
            let mut hand = Rig::with_id(sources[i]);
            let link = hand.connect(ids[i], 2);
            hand.message(Message::Focus { driver: sources[i], host: ids[i], epoch: epochs[i] });
            assert_eq!(hand.focus().host, ids[i]);
            hands.push((hand, link));
        }
    }
    let pump = |nodes: &mut [Rig; 3], links: &mut Vec<seam_net::UnconnectedPeer>| {
        for _ in 0..5 {
            let mut count = 0;
            for i in 0..3 {
                count += forward_inputs(&mut links[i], ids[i], &mut nodes[(i + 1) % 3]);
            }
            if count == 0 {
                return;
            }
        }
        panic!("input relay failed to settle");
    };
    // All three direct downs are in flight before any relayed down arrives.
    for down in [true, false] {
        for i in 0..3 {
            if captured {
                let (hand, link) = &mut hands[i];
                if down {
                    assert!(hand.mock.emit(CapturedEvent::Key { usage: MOD, down }));
                    assert!(hand.mock.emit(CapturedEvent::Button { button: Button::Left, down }));
                } else {
                    // Moving focus generates the epoch-zero ups for the old target.
                    hand.message(Message::Focus {
                        driver: sources[i],
                        host: sources[i],
                        epoch: epochs[i] + 1,
                    });
                }
                assert_eq!(forward_inputs(link, sources[i], &mut nodes[i]), 2);
            } else {
                nodes[i].hold_from(sources[i], if down { epochs[i] } else { 0 }, 0, down);
            }
        }
        pump(&mut nodes, &mut links);
    }
    for node in &mut nodes {
        node.check(&[]);
        if !post_only {
            assert!(!node.receiver.pointer_down());
        }
        node.message(Message::Focus { driver: PEER, host: ids[1], epoch: 5 });
        assert_eq!(node.focus().host, ids[1]);
    }
    pump(&mut nodes, &mut links);
    let pending = nodes.each_ref().map(|n| n.receiver.pointer_down());
    for down in [true, false] {
        nodes[0].hold_from(sources[0], if down { 5 } else { 0 }, 0, down);
        pump(&mut nodes, &mut links);
    }
    assert_eq!((pending, nodes[1].edges()), ([false; 3], (vec![true, false], vec![true, false])));
}

#[test]
fn post_convergence_distinct_origins() {
    observe_cycle([2, 2, 2], false, [20, 21, 22], true);
}

#[test]
fn post_convergence_mixed_origins() {
    observe_cycle([2, 2, 2], false, [20, 21, 11], true);
}

#[test]
fn post_convergence_each_neighbor_also_pressed_directly() {
    observe_cycle([2, 2, 2], false, [12, 10, 11], true);
}

#[test]
fn recheck_transient_cycle_with_staggered_focus() {
    transient_cycle([2, 3, 4], false);
}

#[test]
fn recheck_transient_cycle_with_simultaneous_focus() {
    transient_cycle([2, 2, 2], false);
}

#[test]
fn recheck_cycle_with_captured_presses_and_focus_change_releases() {
    transient_cycle([2, 3, 4], true);
    transient_cycle([2, 2, 2], true);
}

#[test]
fn endpoint_up_at_hop_limit_finishes_the_existing_chain_only_once() {
    let mut b = Rig::new();
    let mut c = Recipient::focus(&mut b, 3);
    let mut d = Recipient::focus(&mut c.rig, 4);
    b.hold(0, true);
    c.deliver();
    d.deliver();
    d.rig.check(&[true]);
    // The up changed paths and now reaches C with two hops already used.
    b.hold(1, false);
    c.deliver();
    d.deliver();
    d.rig.check(&[true, false]);
    b.hold(1, false);
    b.hold(1, true);
    b.hold(1, false);
    c.deliver();
    d.assert_no_input();
    b.check(&[]);
    c.rig.check(&[]);
}

#[test]
fn endpoint_reconnect_accepts_fresh_presses_on_either_path() {
    for (old, fresh) in [(0, 1), (1, 0), (0, 0), (1, 1)] {
        let mut relay = Rig::new();
        let mut d = Recipient::focus(&mut relay, 3);
        relay.hold(old, true);
        d.deliver();
        d.rig.check(&[true]);
        d.disconnect(&mut relay);
        d.rig.check(&[true, false]);
        d.link = relay.connect(HostId::from_u128(3), 4);
        d.rig.connect(LOCAL, 3);
        relay.hold(fresh, true);
        d.deliver();
        d.rig.check(&[true, false, true]);
        if old != fresh {
            relay.hold_at(0, old, false);
            d.assert_no_input();
        }
        relay.hold(fresh, false);
        d.deliver();
        d.rig.check(&[true, false, true, false]);
    }
}

#[test]
fn endpoint_press_in_disconnected_gap_does_not_claim_the_next_link() {
    let mut relay = Rig::new();
    let mut d = Recipient::focus(&mut relay, 3);
    d.disconnect(&mut relay);
    // PeerConnectionLost can precede the control thread's focus update.
    relay.hold(0, true);
    d.link = relay.connect(HostId::from_u128(3), 4);
    d.rig.connect(LOCAL, 3);
    relay.hold(1, true);
    d.deliver();
    d.rig.check(&[true]);
    relay.hold_at(0, 0, false);
    d.assert_no_input();
    relay.hold(1, false);
    d.deliver();
    d.rig.check(&[true, false]);
}

#[test]
fn endpoint_same_path_replacement_between_local_and_remote_balances_both() {
    for path in [0, 1] {
        let mut relay = Rig::new();
        relay.hold(path, true);
        let mut d = Recipient::focus(&mut relay, 3);
        relay.hold(path, true);
        relay.hold(path, false);
        d.deliver();
        relay.check(&[true, false]);
        d.rig.check(&[true, false]);

        relay.hold(path, true);
        relay.message(Message::Focus { driver: PEER, host: LOCAL, epoch: relay.focus().epoch + 1 });
        assert_eq!(relay.focus().host, LOCAL);
        relay.hold(path, true);
        relay.hold(path, false);
        d.deliver();
        relay.check(&[true, false, true, false]);
        d.rig.check(&[true, false, true, false]);
    }
}

#[test]
fn endpoint_lost_path_cannot_repeat_or_release_its_surviving_sibling() {
    for lost in [0, 1] {
        let mut relay = Rig::new();
        let mut a = Recipient::focus(&mut relay, 3);
        relay.hold(lost, true);
        a.deliver();
        let mut b = Recipient::focus(&mut relay, 4);
        relay.hold(1 - lost, true);
        b.deliver();
        a.disconnect(&mut relay);
        a.rig.check(&[true, false]);
        relay.repeat(lost);
        relay.hold_at(0, lost, false);
        a.assert_no_input();
        b.assert_no_input();
        relay.hold(1 - lost, false);
        b.deliver();
        b.rig.check(&[true, false]);
    }
}

#[test]
fn endpoint_repeat_follows_its_path_when_another_is_held_locally() {
    for local in [0, 1] {
        let mut relay = Rig::new();
        relay.hold(local, true);
        let mut d = Recipient::focus(&mut relay, 3);
        relay.hold(1 - local, true);
        relay.repeat(1 - local);
        d.deliver();
        let repeats = |rig: &Rig| {
            rig.mock
                .injected()
                .iter()
                .filter(|e| matches!(e, InjectedEvent::KeyRepeat { usage: MOD }))
                .count()
        };
        assert_eq!((repeats(&relay), repeats(&d.rig)), (0, 1));
        relay.repeat(local);
        d.assert_no_input();
        assert_eq!(repeats(&relay), 1);
        relay.hold(local, false);
        relay.hold(1 - local, false);
        d.deliver();
        relay.check(&[true, false]);
        d.rig.check(&[true, false]);
    }
}

#[test]
fn endpoint_only_a_valid_tracked_up_can_finish_at_the_limit() {
    let mut relay = Rig::new();
    let mut d = Recipient::focus(&mut relay, 3);
    relay.hold(0, true);
    d.deliver();
    relay.hold_at(0, u8::MAX, false);
    relay.repeat(2);
    d.assert_no_input();
    relay.hold_at(0, 2, false);
    d.deliver();
    d.rig.check(&[true, false]);
    relay.hold_at(0, 2, false);
    d.assert_no_input();
}

#[test]
fn relay_recipient_change_leaves_no_hold_after_emergency() {
    for second in [1, 0] {
        let mut relay = Rig::new();
        let mut a = Recipient::focus(&mut relay, 3);
        relay.hold(0, true);
        a.deliver();
        a.rig.check(&[true]);
        let mut b = Recipient::focus(&mut relay, 4);
        relay.hold(second, true);
        b.deliver();
        b.rig.check(&[true]);
        relay.mock.emit(CapturedEvent::EmergencyRelease);
        relay.drain();
        a.deliver();
        b.deliver();
        a.rig.check(&[true, false]);
        b.rig.check(&[true, false]);
    }
}

#[test]
fn relay_recipient_release_follows_each_path_when_focus_moves() {
    for first in [0, 1] {
        let mut relay = Rig::new();
        let mut a = Recipient::focus(&mut relay, 3);
        relay.hold(first, true);
        let mut b = Recipient::focus(&mut relay, 4);
        relay.hold(1 - first, true);
        relay.hold(first, false);
        a.deliver();
        b.deliver();
        a.rig.check(&[true, false]);
        b.rig.check(&[true]);
        relay.hold(1 - first, false);
        b.deliver();
        b.rig.check(&[true, false]);
    }
}

#[test]
fn relay_recipient_same_path_replacement_balances_both_targets() {
    let mut relay = Rig::new();
    let mut a = Recipient::focus(&mut relay, 3);
    relay.hold(0, true);
    let mut b = Recipient::focus(&mut relay, 4);
    relay.hold(0, true);
    relay.hold(0, false);
    a.deliver();
    b.deliver();
    a.rig.check(&[true, false]);
    b.rig.check(&[true, false]);
}

#[test]
fn relay_recipient_local_and_remote_holds_release_on_their_own_paths() {
    for local in [0, 1] {
        let mut relay = Rig::new();
        relay.hold(local, true);
        let mut target = Recipient::focus(&mut relay, 3);
        relay.hold(1 - local, true);
        target.deliver();
        target.rig.check(&[true]);
        relay.hold(1 - local, false);
        target.deliver();
        target.rig.check(&[true, false]);
        relay.check(&[true]);
        relay.hold(local, false);
        relay.check(&[true, false]);
    }
}

#[test]
fn relay_recipient_disconnect_clears_both_targets() {
    let mut relay = Rig::new();
    let mut a = Recipient::focus(&mut relay, 3);
    relay.hold(0, true);
    let mut b = Recipient::focus(&mut relay, 4);
    relay.hold(1, true);
    relay.job(InjectJob::PeerConnectionLost { peer_id: PEER });
    a.deliver();
    b.deliver();
    a.rig.check(&[true, false]);
    b.rig.check(&[true, false]);
}

#[test]
fn relay_recipient_normal_reroute_releases_the_original_target() {
    let mut relay = Rig::new();
    let mut a = Recipient::focus(&mut relay, 3);
    relay.hold(0, true);
    let mut b = Recipient::focus(&mut relay, 4);
    relay.hold(1, false);
    a.deliver();
    b.deliver();
    a.rig.check(&[true, false]);
    b.rig.check(&[]);
    relay.hold(1, true);
    relay.hold(0, false);
    b.deliver();
    b.rig.check(&[true, false]);
}

#[test]
fn delayed_relay_up_after_force_local_keeps_a_fresh_direct_hold() {
    let mut r = Rig::new();
    r.hold(1, true);
    r.engine.force_local();
    r.drain();
    r.hold(0, true);
    r.hold(1, false);
    r.check(&[true, false, true]);
    r.hold(0, false);
    r.check(&[true, false, true, false]);
}

#[test]
fn repeated_emergencies_keep_outstanding_releases_on_both_paths() {
    for first in [0, 1] {
        let mut r = Rig::new();
        for hops in [first, 1 - first] {
            r.hold(hops, true);
            r.mock.emit(CapturedEvent::EmergencyRelease);
            r.drain();
        }
        r.check(&[true, false, true, false]);
        // A fresh press supersedes the second release, but the first is still in flight.
        r.hold(1 - first, true);
        r.hold(first, false);
        r.check(&[true, false, true, false, true]);
        r.hold(1 - first, false);
        r.check(&[true, false, true, false, true, false]);
    }
}

#[test]
fn a_release_that_changed_path_still_ends_an_undrained_press() {
    for first in [0, 1] {
        let mut r = Rig::new();
        r.hold(first, true);
        r.hold(1 - first, false);
        r.check(&[true, false]);
    }
}

#[test]
fn an_old_release_is_forgotten_when_it_arrives_or_its_link_ends() {
    for reconnect in [false, true] {
        let mut r = Rig::new();
        r.hold(1, true);
        r.engine.force_local();
        r.drain();
        if reconnect {
            r.job(InjectJob::PeerConnectionLost { peer_id: PEER });
            r.connect(PEER, 2);
        } else {
            r.hold(1, false);
        }
        r.hold(0, true);
        r.hold(1, false);
        r.check(&[true, false, true, false]);
    }
}

#[test]
fn old_relay_press_cannot_restart_a_drag_after_emergency() {
    let mut r = Rig::new();
    let epoch = r.focus().epoch;
    r.hold(1, true);
    r.mock.emit(CapturedEvent::EmergencyRelease);
    r.drain();
    assert_eq!(r.focus().epoch, epoch + 1);
    r.check(&[true, false]);
    r.hold_at(epoch, 1, true);
    r.check(&[true, false]);
    r.hold(1, true);
    r.hold(1, false);
    r.check(&[true, false, true, false]);
}

#[test]
fn up_for_an_emergency_drained_relay_cannot_end_a_new_local_hold() {
    for first in [0, 1] {
        let mut r = Rig::new();
        let host = HostId::from_u128(3);
        let mut far = r.connect(host, 2);
        r.message(Message::Focus { driver: PEER, host, epoch: r.focus().epoch + 1 });
        assert_eq!(r.focus().host, host);
        r.hold(first, true);
        r.mock.emit(CapturedEvent::EmergencyRelease);
        r.drain();
        r.check(&[]);
        let sent: Vec<_> = std::iter::from_fn(|| far.next_message()).collect();
        assert!(sent.iter().any(|m| matches!(m, Message::Key { usage: MOD, down: true, .. })));
        assert!(sent
            .iter()
            .any(|m| matches!(m, Message::MouseButton { button: Button::Left, down: true, .. })));
        r.hold(1 - first, true);
        r.hold(first, false);
        r.check(&[true]);
        r.hold(1 - first, false);
        r.check(&[true, false]);
    }
}

#[test]
fn up_for_a_rejected_old_press_cannot_end_a_fresh_hold() {
    for first in [1, 0] {
        let mut r = Rig::new();
        let old = r.focus().epoch;
        r.mock.emit(CapturedEvent::EmergencyRelease);
        r.drain();
        r.hold_at(old, first, true);
        r.check(&[]);
        r.hold(1 - first, true);
        // A synthesized release carries no epoch.
        r.hold_at(0, first, false);
        r.check(&[true]);
        r.hold(1 - first, false);
        r.check(&[true, false]);
    }
}

#[test]
fn rejecting_a_late_press_keeps_the_live_paths_release() {
    for hops in [0, 1] {
        let mut r = Rig::new();
        let old = r.focus().epoch;
        r.mock.emit(CapturedEvent::EmergencyRelease);
        r.drain();
        r.hold(hops, true);
        r.hold_at(old, hops, true);
        r.hold(hops, false);
        r.check(&[true, false]);
        // Without an outstanding up, a release can still arrive over a different path.
        r.hold(1 - hops, true);
        r.hold(hops, false);
        r.check(&[true, false, true, false]);
    }
}

#[test]
fn normal_handoff_accepts_previous_epoch_relay_press() {
    for after_emergency in [false, true] {
        let mut r = Rig::new();
        if after_emergency {
            r.mock.emit(CapturedEvent::EmergencyRelease);
            r.drain();
        }
        let epoch = r.focus().epoch;
        r.message(Message::FocusGrant {
            driver: PEER,
            to: LOCAL,
            epoch: epoch + 1,
            display_id: 1,
            x: 10.,
            y: 15.,
        });
        assert_eq!(r.focus().epoch, epoch + 1);
        r.hold_at(epoch, 1, true);
        r.hold(1, false);
        r.check(&[true, false]);
    }
}

#[test]
fn full_queue_release_cannot_overtake_a_reconnected_peers_fresh_hold() {
    let mut r = Rig::new();
    r.hold(0, true);
    // Keep both control workers asleep until the replacement link has sent a new press.
    let (sleeping, ready) = flume::unbounded();
    let (resume, paused) = flume::unbounded::<()>();
    for _ in 0..2 {
        let (sleeping, paused) = (sleeping.clone(), paused.clone());
        r.engine.runtime.as_ref().unwrap().spawn(async move {
            sleeping.send(()).unwrap();
            let _ = paused.recv();
        });
    }
    for _ in 0..2 {
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let (ack, _rx) = flume::unbounded();
    for _ in 0..INJECT_QUEUE_CAP {
        r.engine.shared.inject_tx.try_send(InjectJob::Barrier { ack: ack.clone() }).unwrap();
    }
    r.mock.emit(CapturedEvent::EmergencyRelease);
    r.drain();
    let released = !r.receiver.pointer_down();
    r.job(InjectJob::PeerConnectionLost { peer_id: PEER });
    r.connect(PEER, 2);
    r.hold(0, true);
    r.check(&[true, false, true]);
    drop(resume);
    if !released {
        let late = r.engine.stepped_jobs.as_ref().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
        r.job(late);
    }
    r.check(&[true, false, true]);
    assert!(released);
    r.hold(0, false);
    r.check(&[true, false, true, false]);
}

#[test]
fn silence_during_handoff_keeps_the_second_hold_until_disconnect() {
    for first in [0, 1] {
        let mut r = Rig::new();
        r.hold(first, true);
        r.hold(1 - first, true);
        r.check(&[true]);
        for hops in [0, 1] {
            r.message(Message::Key {
                epoch: r.focus().epoch,
                motion_seq: 0,
                cum_dx: 0.,
                cum_dy: 0.,
                usage: hid::KEY_A,
                down: true,
                hops,
            });
        }
        r.job(InjectJob::PeerControlSilent { peer_id: PEER });
        let letters: Vec<_> = r
            .mock
            .injected()
            .into_iter()
            .filter_map(|e| match e {
                InjectedEvent::Key { usage: hid::KEY_A, down } => Some(down),
                _ => None,
            })
            .collect();
        assert_eq!(letters, [true, false]);
        r.hold(first, false);
        r.check(&[true]);
        r.job(InjectJob::PeerConnectionLost { peer_id: PEER });
        r.check(&[true, false]);
        r.connect(PEER, 2);
        r.hold(0, true);
        // The control task catches up after the inject queue installed the new link.
        handle_peer_disconnected(&r.engine.shared, PEER, 1, "simulated".into(), false);
        assert_eq!(r.engine.shared.hot.lock().unwrap().peer_routes[&PEER].1.conn_id(), 2);
        r.hold(0, false);
        r.check(&[true, false, true, false]);
    }
}

#[test]
fn emergency_during_handoff_releases_remote_holds_before_link_loss() {
    for chord in [false, true] {
        let mut r = Rig::new();
        r.hold(0, true);
        r.check(&[true]);
        r.message(Message::Focus { driver: PEER, host: PEER, epoch: r.focus().epoch + 1 });
        assert!(r.mock.is_grabbed());
        if chord {
            r.chord();
        } else {
            r.mock.emit(CapturedEvent::EmergencyRelease);
        }
        r.drain();
        assert!(!r.mock.is_grabbed());
        assert_eq!(r.focus().host, LOCAL);
        r.check(&[true, false]);
        r.job(InjectJob::PeerConnectionLost { peer_id: PEER });
        r.connect(PEER, 2);
        r.check(&[true, false]);
        assert!(!r.mock.is_grabbed());
    }
}

#[test]
fn local_emergency_chord_releases_a_remote_drag_even_without_a_focus_change() {
    let mut r = Rig::new();
    r.hold(0, true);
    r.check(&[true]);
    r.chord();
    r.drain();
    r.check(&[true, false]);
    r.hold(0, true);
    assert!(r.mock.emit(CapturedEvent::Key { usage: hid::KEY_ESCAPE, down: true }));
    r.drain();
    r.check(&[true, false, true]);
    r.hold(0, false);
    r.check(&[true, false, true, false]);
}

#[test]
fn force_local_releases_remote_holds_without_replaying_cumulative_motion() {
    let mut r = Rig::new();
    let epoch = r.focus().epoch;
    let motion = Motion { epoch, seq: 1, cum_dx: 40., cum_dy: 0. };
    assert_eq!(r.receiver.apply_motion(PEER, motion, epoch), Some((40., 0.)));
    r.hold(0, true);
    r.check(&[true]);
    r.engine.force_local();
    r.drain();
    r.check(&[true, false]);
    assert_eq!(r.focus().epoch, epoch);
    let next = Motion { seq: 2, cum_dx: 43., ..motion };
    assert_eq!(r.receiver.apply_motion(PEER, next, epoch), Some((3., 0.)));
}

#[test]
fn disconnect_during_forwarding_returns_home_and_swallows_the_old_releases() {
    let mut r = Rig::new();
    r.job(InjectJob::PeerConnectionLost { peer_id: PEER });
    let mut far = r.connect(PEER, 2);
    let epoch = r.focus().epoch + 1;
    r.message(Message::Focus { driver: LOCAL, host: PEER, epoch });
    assert!(r.mock.is_grabbed());
    let key = |down| CapturedEvent::Key { usage: hid::KEY_A, down };
    let button = |down| CapturedEvent::Button { button: Button::Left, down };
    assert!(r.mock.emit(key(true)));
    assert!(r.mock.emit(button(true)));
    let sent: Vec<_> = std::iter::from_fn(|| far.next_message()).collect();
    assert!(sent.iter().any(|m| matches!(m, Message::Key { usage: hid::KEY_A, down: true, .. })));
    assert!(sent.iter().any(|m| matches!(m, Message::MouseButton { button: Button::Left, down: true, .. })));
    r.job(InjectJob::PeerConnectionLost { peer_id: PEER });
    let effects = {
        let mut hot = r.engine.shared.hot.lock().unwrap();
        hot.peer_routes.remove(&PEER);
        let actions = hot.lost_route(PEER, true);
        resolve_focus_actions(&mut hot, actions)
    };
    effects.execute(&r.engine.shared);
    r.drain();
    assert!(!r.mock.is_grabbed());
    assert_eq!(r.focus().host, LOCAL);
    let mut fresh = r.connect(PEER, 3);
    r.message(Message::Focus { driver: LOCAL, host: PEER, epoch });
    assert!(!r.mock.is_grabbed());
    assert!(r.mock.emit(key(true)), "old repeat reached the local device");
    assert!(r.mock.emit(key(false)));
    assert!(r.mock.emit(button(false)));
    assert!(!r.mock.emit(key(true)), "fresh local press was swallowed");
    assert!(!r.mock.emit(key(false)));
    assert!(!std::iter::from_fn(|| fresh.next_message())
        .any(|m| matches!(m, Message::Key { .. } | Message::KeyRepeat { .. } | Message::MouseButton { .. })));
}

#[test]
fn emergency_releases_in_flight_presses_already_relayed_to_the_next_host() {
    let mut r = Rig::new();
    let host = HostId::from_u128(3);
    let mut far = r.connect(host, 2);
    r.message(Message::Focus { driver: PEER, host, epoch: r.focus().epoch + 1 });
    assert_eq!(r.focus().host, host);
    r.hold(0, true);
    r.mock.emit(CapturedEvent::EmergencyRelease);
    r.drain();
    let mut keys = vec![];
    let mut buttons = vec![];
    while let Some(message) = far.next_message() {
        match message {
            Message::Key { usage: MOD, down, hops: 1, .. } => keys.push(down),
            Message::MouseButton { button: Button::Left, down, hops: 1, .. } => buttons.push(down),
            _ => {}
        }
    }
    assert_eq!(keys, [true, false]);
    assert_eq!(buttons, [true, false]);
    r.job(InjectJob::PeerConnectionLost { peer_id: PEER });
    assert!(far.next_message().is_none());
    r.check(&[]);
}

#[test]
fn full_inject_queue_does_not_drop_the_emergency_release() {
    let mut r = Rig::new();
    r.hold(0, true);
    let (ack, _rx) = flume::unbounded();
    for _ in 0..INJECT_QUEUE_CAP {
        r.engine.shared.inject_tx.try_send(InjectJob::Barrier { ack: ack.clone() }).unwrap();
    }
    for _ in 0..32 {
        r.mock.emit(CapturedEvent::EmergencyRelease);
    }
    let jobs = r.engine.stepped_jobs.as_ref().unwrap();
    for _ in 0..INJECT_QUEUE_CAP {
        assert!(matches!(jobs.try_recv(), Ok(InjectJob::Barrier { .. })));
    }
    // While full, no new press could enter between the requests.
    let release = jobs.try_recv().unwrap();
    assert!(matches!(release, InjectJob::ReleaseHeld));
    assert!(jobs.is_empty());
    r.job(release);
    r.check(&[true, false]);
}
