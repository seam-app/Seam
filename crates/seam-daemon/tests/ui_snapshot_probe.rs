use seam_daemon::mock::{InjectedEvent, MockHandle, MockPlatform};
use seam_daemon::{
    DisplayInfo, Engine, EngineEvent, EngineStartOptions, EventReceiver, Layout, Os, Placement,
};
use seam_platform::CapturedEvent;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, thread};
use uuid::Uuid;

fn start(root: &Path, name: &str) -> (Engine, MockHandle) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).unwrap();
    let display = DisplayInfo {
        id: 1,
        name: name.into(),
        local_x: 0,
        local_y: 0,
        width: 32_000,
        height: 1080,
        scale: 1.0,
        primary: true,
    };
    let (mock, backend) = MockPlatform::with_os_and_downloads(
        Os::Windows,
        vec![display],
        Some(dir.join("downloads")),
    );
    let opts = EngineStartOptions {
        // These add several computers in a row; joining that closes by itself has its own tests.
        auto_close_joins: false,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        enable_mdns: false,
        host_name: Some(name.into()),
        ..Default::default()
    };
    (
        Engine::start_with_backend(dir, backend, opts).unwrap(),
        mock,
    )
}

fn wait(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

fn events(rx: &mut EventReceiver<EngineEvent>) -> Vec<EngineEvent> {
    let mut events = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(event) => events.push(event),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => return events,
            Err(error) => panic!("lost engine events: {error}"),
        }
    }
}

// Measures actual production-engine notifications with only in-memory device backends.
#[test]
#[ignore]
fn snapshot_events_during_input() {
    let root = std::env::temp_dir().join(format!("seam-snapshot-probe-{}", Uuid::new_v4()));
    let (a, input_a) = start(&root, "owner");
    let (b, input_b) = start(&root, "joiner");
    let code = a.create_space("UI probe", None).unwrap();
    let endpoint = a.listen_addr().unwrap();
    b.join_space_at(&code, None, &[endpoint]).unwrap();
    wait(|| input_b.is_grabbed());
    let aid = a.snapshot().local.id;
    let bid = b.snapshot().local.id;
    let layout = Layout::new(
        10,
        aid,
        [(aid, 0), (bid, 32_000)]
            .into_iter()
            .map(|(host, gx)| Placement {
                host,
                display_id: 1,
                gx,
                gy: 0,
                w: 32_000,
                h: 1080,
            })
            .collect(),
    );
    a.set_layout(layout).unwrap();
    wait(|| b.snapshot().layout.version >= 11);
    thread::sleep(Duration::from_secs(1));
    for trial in 1..=3 {
        for motion in [false, true] {
            input_a.clear_injected();
            let (mut ea, mut eb) = (a.subscribe(), b.subscribe());
            let start = Instant::now();
            if motion {
                for tick in 0..3000 {
                    let next = start + Duration::from_millis(tick);
                    thread::sleep(next.saturating_duration_since(Instant::now()));
                    assert!(input_b.emit(CapturedEvent::Move {
                        x: 100.0,
                        y: 100.0,
                        dx: 1.0,
                        dy: 0.0
                    }));
                }
            } else {
                thread::sleep(Duration::from_secs(3));
            }
            let elapsed = start.elapsed();
            let counts = (events(&mut ea), events(&mut eb));
            if motion {
                assert!(
                    input_a.wait_for_injected(Duration::from_secs(2), |injected| {
                        injected
                            .iter()
                            .filter_map(|ev| match ev {
                                InjectedEvent::MoveRel { dx, .. } => Some(*dx),
                                _ => None,
                            })
                            .sum::<f64>()
                            == 3000.0
                    })
                );
            }
            println!(
                "trial={trial} motion={motion} seconds={:.3} owner={:?} joiner={:?}",
                elapsed.as_secs_f64(),
                counts.0,
                counts.1
            );
        }
    }
    let mut rx = a.subscribe();
    assert!(input_a.emit(CapturedEvent::Move {
        x: 31999.0,
        y: 400.0,
        dx: 5.0,
        dy: 0.0
    }));
    wait(|| a.snapshot().active_host == bid && b.snapshot().active_host == bid);
    let focus = events(&mut rx);
    assert!(focus.contains(&EngineEvent::ActiveHostChanged));
    assert!(focus.contains(&EngineEvent::SnapshotChanged));
    b.leave_space();
    wait(|| {
        a.snapshot().peers.iter().all(|p| p.id != bid || !p.online)
            && a.snapshot().active_host == aid
    });
    thread::sleep(Duration::from_millis(100));
    let disconnect = events(&mut rx);
    assert!(disconnect
        .iter()
        .any(|e| matches!(e, EngineEvent::PeerDisconnected { .. })));
    b.join_space_at(&code, None, &[endpoint]).unwrap();
    wait(|| a.snapshot().peers.iter().any(|p| p.id == bid && p.online) && input_b.is_grabbed());
    thread::sleep(Duration::from_millis(100));
    let reconnect = events(&mut rx);
    assert!(reconnect.contains(&EngineEvent::SnapshotChanged));
    println!("focus={focus:?} disconnect={disconnect:?} reconnect={reconnect:?}");
    a.shutdown();
    b.shutdown();
    drop((a, b));
    fs::remove_dir_all(root).unwrap();
}
