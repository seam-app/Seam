use super::*;

#[test]
fn held_edges_release_once_on_focus_change_and_peer_restart() {
    let receiver_dir = temp_config_dir("input-receiver");
    let sender_dir = temp_config_dir("input-sender");
    let receiver_id = Uuid::from_u128(761);
    let sender_id = Uuid::from_u128(762);
    let (sink, backend) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
    let receiver = Engine::start_with_backend(
        receiver_dir.clone(),
        backend,
        loopback_start_opts(receiver_id, "Receiver"),
    )
    .unwrap();
    let start_sender = || {
        let (source, backend) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1920, 1080)]);
        let engine = Engine::start_with_backend(
            sender_dir.clone(),
            backend,
            loopback_start_opts(sender_id, "Sender"),
        )
        .unwrap();
        (source, engine)
    };
    let (source, sender) = start_sender();
    let code = receiver.create_space("Edges", None).unwrap();
    let addr = receiver.listen_addr().unwrap();
    sender.join_space_at(&code, None, &[addr]).unwrap();
    let ready = |engine: &Engine| {
        let snap = engine.snapshot();
        snap.active_host == receiver_id
            && snap.peers.iter().any(|p| {
                p.id == receiver_id && p.link.as_ref().is_some_and(|l| l.transport == "udp")
            })
    };
    let timeout = Duration::from_secs(5);
    assert!(wait_until(timeout, || ready(&sender) && source.is_grabbed()));
    let key = |down| CapturedEvent::Key {
        usage: hid::KEY_A,
        down,
    };
    let received = |down| InjectedEvent::Key {
        usage: hid::KEY_A,
        down,
    };
    let key_states = |events: &[InjectedEvent]| -> Vec<bool> {
        events
            .iter()
            .filter_map(|e| match e {
                InjectedEvent::Key {
                    usage: hid::KEY_A,
                    down,
                } => Some(*down),
                _ => None,
            })
            .collect()
    };

    // A handoff ends a burst with one key still physically held on the sender.
    for down in [true, false, true, false, true] {
        assert!(source.emit(key(down)));
    }
    sender.force_local();
    assert!(sink.wait_for_injected(timeout, |ev| key_states(ev)
        == [true, false, true, false, true, false]));
    assert!(wait_until(timeout, || receiver.snapshot().active_host == sender_id));
    source.emit(key(false));
    // Deliberate local click on sender exits emergency release (SEAM-08-03), then receiver takes
    // focus back so sender grabs again.
    source.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true,
    });
    source.emit(CapturedEvent::Button {
        button: Button::Left,
        down: false,
    });
    receiver.force_local();
    assert!(wait_until(timeout, || ready(&sender) && source.is_grabbed()));
    // Local click on receiver exits receiver's emergency release so later crossings can grant to it.
    sink.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true,
    });
    sink.emit(CapturedEvent::Button {
        button: Button::Left,
        down: false,
    });
    assert!(key_states(&source.injected()).is_empty());

    sink.clear_injected();
    assert!(source.emit(key(true)));
    assert!(source.emit(CapturedEvent::Button {
        button: Button::Left,
        down: true
    }));
    assert!(
        sink.wait_for_injected(timeout, |ev| ev.contains(&InjectedEvent::Button {
            button: Button::Left,
            down: true
        }))
    );
    sender.shutdown();
    assert!(
        sink.wait_for_injected(timeout, |ev| ev.contains(&received(false))
            && ev.contains(&InjectedEvent::Button {
                button: Button::Left,
                down: false
            }))
    );
    assert!(wait_until(timeout, || receiver
        .snapshot()
        .peers
        .iter()
        .all(|p| p.id != sender_id || !p.online)));
    let (source, sender) = start_sender();
    sender.connect_manual(&addr.to_string()).unwrap();
    assert!(wait_until(timeout, || ready(&sender)));
    cross_after_restart(&sender, &source, &receiver, &sink);
    for down in [true, false] {
        assert!(source.emit(key(down)));
    }
    assert!(sink.wait_for_injected(timeout, |ev| key_states(ev) == [true, false, true, false]));
    sender.shutdown();
    assert!(wait_until(timeout, || receiver
        .snapshot()
        .peers
        .iter()
        .all(|p| p.id != sender_id || !p.online)));
    assert_eq!(key_states(&sink.injected()), [true, false, true, false]);
    let buttons: Vec<_> = sink
        .injected()
        .iter()
        .filter_map(|e| match e {
            InjectedEvent::Button {
                button: Button::Left,
                down,
            } => Some(*down),
            _ => None,
        })
        .collect();
    assert_eq!(buttons, [true, false]);
    receiver.shutdown();
    let _ = std::fs::remove_dir_all(receiver_dir);
    let _ = std::fs::remove_dir_all(sender_dir);
}
