//! Run alone with --release --features input-bench -- --ignored --nocapture.
use super::*;
use crate::tests::{loopback_config, test_host, test_solo_owner_membership};
use radio::{Profile, Radio};
use tokio::time::sleep;

mod radio;

#[derive(Clone, Copy)]
pub(crate) enum ControlStage {
    Enqueue,
    Write,
    Flushed,
    Read,
}

type StageMarks = [Mutex<Vec<(u64, Instant)>>; 4];

const fn stage_marks() -> StageMarks {
    [const { Mutex::new(Vec::new()) }; 4]
}

static TRACE_FOCUS: AtomicBool = AtomicBool::new(false);
static FOCUS: StageMarks = stage_marks();
static LAYOUT: StageMarks = stage_marks();
static OFFER: StageMarks = stage_marks();
static BULK_WAITS: Mutex<Vec<[u64; 3]>> = Mutex::new(Vec::new());

pub(crate) fn bulk_wait(start: Instant, flushed: Instant, deadline: Instant, woke: Instant) {
    if TRACE_FOCUS.load(Ordering::Relaxed) {
        BULK_WAITS.lock().unwrap().push([
            (flushed - start).as_micros() as u64,
            deadline.saturating_duration_since(flushed).as_micros() as u64,
            woke.saturating_duration_since(deadline.max(flushed))
                .as_micros() as u64,
        ]);
    }
}

pub(crate) fn control_mark(msg: &Message, stage: ControlStage, at: impl FnOnce() -> Instant) {
    let (marks, id) = match msg {
        Message::Focus { epoch, .. } => (&FOCUS, *epoch),
        Message::Layout(layout) => (&LAYOUT, layout.version),
        Message::ClipboardOffer(meta) => (&OFFER, meta.seq),
        _ => return,
    };
    if TRACE_FOCUS.load(Ordering::Relaxed) {
        let time = at();
        marks[stage as usize].lock().unwrap().push((id, time));
    }
}

fn print_control_stages(
    name: &str,
    marks: &StageMarks,
    profile: Profile,
    loaded: bool,
    expected: usize,
) {
    let [enqueued, written, flushed, read] = marks.each_ref().map(|marks| {
        std::mem::take(&mut *marks.lock().unwrap())
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    });
    assert_eq!(
        [enqueued.len(), written.len(), flushed.len(), read.len()],
        [expected; 4]
    );
    let mut stages = [vec![], vec![], vec![]];
    for (epoch, start) in enqueued {
        let write = written[&epoch];
        for (samples, interval) in
            stages
                .iter_mut()
                .zip([write - start, flushed[&epoch] - write, read[&epoch] - write])
        {
            samples.push(interval.as_micros() as u64);
        }
    }
    let [queue, syscall, path] = stages.map(|s| LatencySummary::from_samples(&s).p99_us / 1000.0);
    println!("{name} {profile:?} loaded={loaded} n={expected} enqueue_to_write={queue:.3} write_to_flush={syscall:.3} write_to_read={path:.3}");
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

#[cfg(windows)]
fn process_cpu_ms() -> f64 {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(
            process: isize,
            created: *mut u64,
            exited: *mut u64,
            kernel: *mut u64,
            user: *mut u64,
        ) -> i32;
    }
    let (mut c, mut e, mut k, mut u) = (0, 0, 0, 0);
    // FILETIME has two u32 fields, and these aligned u64 buffers also fit its layout.
    assert_ne!(
        unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) },
        0
    );
    (k + u) as f64 / 10_000.0
}

#[cfg(not(windows))]
fn process_cpu_ms() -> f64 {
    f64::NAN
}

fn advertise(a: &NetNode, b: HostId, addr: SocketAddr) {
    a.shared
        .discovered_addrs
        .lock()
        .unwrap()
        .insert(b, vec![addr]);
    ensure_peer_dialer(a.shared.clone(), b);
}

async fn until(mut ready: impl FnMut() -> bool) {
    timeout(Duration::from_secs(12), async {
        while !ready() {
            sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("measurement timed out");
}

fn motion(seq: u64, epoch: u64) -> Motion {
    Motion {
        epoch,
        seq,
        cum_dx: seq as f64,
        cum_dy: 0.0,
    }
}

#[derive(Default)]
struct Samples {
    motion: Mutex<Vec<u64>>,
    audio: Mutex<Vec<u64>>,
    control: Mutex<Vec<u64>>,
    meta: Mutex<Vec<u64>>,
    layout: Mutex<Vec<u64>>,
    last: AtomicU64,
    first_rx_us: AtomicU64,
    lost: AtomicU64,
}

struct Meter {
    at: Instant,
    cpu: f64,
    bytes: u64,
    timers: [usize; 4],
}
impl Meter {
    fn start(r: &Radio) -> Self {
        Self {
            at: Instant::now(),
            cpu: process_cpu_ms(),
            bytes: r.bytes.load(Ordering::Relaxed),
            timers: std::array::from_fn(|i| input_trace::TIMER_WAKES[i].load(Ordering::Relaxed)),
        }
    }
    fn print(&self, phase: &str, r: &Radio) {
        let secs = self.at.elapsed().as_secs_f64();
        let timers: [f64; 4] = std::array::from_fn(|i| {
            (input_trace::TIMER_WAKES[i].load(Ordering::Relaxed) - self.timers[i]) as f64 / secs
        });
        println!(
            "METER {phase} bytes/s={:.1} cpu_ms/s={:.1} timers/s={timers:.1?}",
            (r.bytes.load(Ordering::Relaxed) - self.bytes) as f64 / secs,
            (process_cpu_ms() - self.cpu) / secs
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "paired encrypted loopback measurement"]
async fn connection_matrix() {
    let _timer = crate::priority::ScopedTimerResolution::acquire_1ms();
    let mdns_roam = std::env::var_os("SEAM_MDNS_ROAM").is_some();
    let short_recovery = std::env::var_os("SEAM_SHORT_RECOVERY").is_some();
    let recovery = mdns_roam || short_recovery || std::env::var_os("SEAM_RECOVERY").is_some();
    let idle_only = std::env::var_os("SEAM_IDLE_ONLY").is_some();
    let idle_window = Duration::from_secs(if idle_only { 60 } else { 2 });
    let selected = std::env::var("SEAM_CONNECTION_PROFILE")
        .ok()
        .map(|name| match name.as_str() {
            "Clean" => Profile::Clean,
            "W1" => Profile::W1,
            "W2" => Profile::W2,
            "W3" => Profile::W3,
            _ => panic!("unknown connection profile {name}"),
        });
    for profile in [Profile::Clean, Profile::W1, Profile::W2, Profile::W3] {
        if selected.is_some_and(|selected| selected != profile) {
            continue;
        }
        if idle_only && profile != Profile::Clean {
            continue;
        }
        if recovery && profile != Profile::W2 {
            continue;
        }
        let radio = Radio::new(profile);
        let secret = crate::SpaceSecret::from_code("TEST1-CODE2").unwrap();
        let a = test_host(1, "Member", Os::Windows);
        let b = test_host(2, "Owner", Os::MacOs);
        let ka = NodeIdentity::generate();
        let kb = NodeIdentity::generate();
        let mem = test_solo_owner_membership(&b, &kb, &secret);
        let mut cfg = loopback_config(b.clone(), kb.clone(), mem);
        if !mdns_roam {
            cfg.bind_addr = Some("127.0.0.2:0".parse().unwrap());
        }
        let epoch = Instant::now();
        let samples = Arc::new(Samples::default());
        let s = samples.clone();
        let (owner, mut events_b) = NetNode::start_with_input_handler(cfg, move |_, event| {
            let now = epoch.elapsed().as_micros() as u64;
            match event {
                NetInputEvent::Motion(m) => {
                    s.motion.lock().unwrap().push(now - m.epoch);
                    if recovery && s.last.load(Ordering::Relaxed) != m.seq {
                        s.first_rx_us.store(now, Ordering::Relaxed);
                    }
                    s.last.store(m.seq, Ordering::Release);
                }
                NetInputEvent::Message(Message::Focus { epoch, .. }) => {
                    s.control.lock().unwrap().push(now - epoch)
                }
                NetInputEvent::ConnectionLost => {
                    s.lost.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        })
        .await
        .unwrap();
        let s = samples.clone();
        tokio::spawn(async move {
            while let Some(ev) = events_b.recv().await {
                if let NetEvent::Message { message, .. } = ev {
                    let now = epoch.elapsed().as_micros() as u64;
                    match message {
                        Message::Layout(l) => s.layout.lock().unwrap().push(now - l.version),
                        Message::ClipboardOffer(m) => s.meta.lock().unwrap().push(now - m.seq),
                        _ => {}
                    }
                }
            }
        });
        let addr = radio.tcp(owner.local_addr(), true).await;
        let t = Instant::now();
        let joined = crate::try_join_addr(addr, a.clone(), &ka, secret.psk())
            .await
            .unwrap();
        let join_ms = ms(t.elapsed());
        let mem = SpaceMembership {
            space_state: joined.space_state.clone(),
            member_psk: joined.member_psk,
            join_psk: None,
            join_code_tag_hex: None,
            is_owner: false,
        };
        let space_tag = mem.space_tag_hex();
        let mut cfg = loopback_config(a.clone(), ka.clone(), mem);
        cfg.enable_mdns = mdns_roam;
        let (member, _events_a) = NetNode::start(cfg).await.unwrap();
        if profile == Profile::Clean {
            let meter = Meter::start(&radio);
            sleep(idle_window).await;
            meter.print("unconnected", &radio);
        }
        let port = radio
            .udp(member.udp_local_addr(), owner.udp_local_addr())
            .await;
        input_trace::LOOPBACK_RELAY_PORT.store(port, Ordering::Release);
        let t = Instant::now();
        advertise(&member, b.id, addr);
        until(|| member.peer_sender(b.id).is_some()).await;
        let hello_ms = ms(t.elapsed());
        until(|| member.is_peer_udp_active(b.id)).await;
        println!(
            "CONNECT {profile:?} join_ms={join_ms:.2} member_ms={hello_ms:.2} udp_ms={:.2}",
            ms(t.elapsed())
        );
        let peer = member.peer_sender(b.id).unwrap();
        if recovery {
            for duration in [100, 500, 2000, 5000] {
                radio.down.store(true, Ordering::Release);
                sleep(Duration::from_millis(duration)).await;
                let t = Instant::now();
                radio.down.store(false, Ordering::Release);
                until(|| {
                    let _ = member
                        .send_motion(b.id, motion(duration, epoch.elapsed().as_micros() as u64));
                    samples.last.load(Ordering::Acquire) == duration
                })
                .await;
                let delivery = ms(t.elapsed());
                let first_rx_ms = (samples.first_rx_us.load(Ordering::Acquire)
                    - t.duration_since(epoch).as_micros() as u64)
                    as f64
                    / 1000.0;
                until(|| member.is_peer_udp_active(b.id)).await;
                println!(
                    "RECOVER {duration} input_ms={delivery:.2} first_rx_ms={first_rx_ms:.3} udp_ms={:.2} releases={}",
                    ms(t.elapsed()),
                    samples.lost.load(Ordering::Relaxed)
                );
                if duration <= 2000 {
                    assert_eq!(member.peer_sender(b.id).unwrap().conn_id(), peer.conn_id());
                }
                if short_recovery && duration == 500 {
                    break;
                }
                sleep(Duration::from_millis(300)).await;
            }
            if short_recovery {
                member.shutdown();
                owner.shutdown();
                input_trace::LOOPBACK_RELAY_PORT.store(0, Ordering::Release);
                continue;
            }
            radio.udp_down.store(true, Ordering::Release);
            until(|| member.peer_sender(b.id).unwrap().is_udp_fallback()).await;
            let t = Instant::now();
            radio.udp_down.store(false, Ordering::Release);
            until(|| member.is_peer_udp_active(b.id)).await;
            println!("UDP-ONLY recover_ms={:.2}", ms(t.elapsed()));
            radio.down.store(true, Ordering::Release);
            sleep(Duration::from_millis(550)).await;
            let old = member.peer_sender(b.id).unwrap().conn_id();
            input_trace::LOOPBACK_RELAY_PORT.store(0, Ordering::Release);
            let t = Instant::now();
            let (tx, _rx) = mpsc::channel(8);
            let publisher = if mdns_roam {
                let handle = DiscoveryHandle::start(
                    &b,
                    owner.local_addr().port(),
                    &space_tag,
                    None,
                    true,
                    tx,
                )
                .unwrap();
                until(|| {
                    member
                        .shared
                        .discovered_addrs
                        .lock()
                        .unwrap()
                        .get(&b.id)
                        .is_some_and(|addrs| addrs.contains(&owner.local_addr()))
                })
                .await;
                println!("MDNS resolved_ms={:.2}", ms(t.elapsed()));
                Some(handle)
            } else {
                advertise(&member, b.id, owner.local_addr());
                None
            };
            until(|| {
                if let Some(p) = member.peer_sender(b.id).filter(|p| p.conn_id() != old) {
                    let _ = p.send_motion(motion(8888, epoch.elapsed().as_micros() as u64));
                }
                samples.last.load(Ordering::Acquire) == 8888
            })
            .await;
            println!(
                "ROAM input_ms={:.2} releases={}",
                ms(t.elapsed()),
                samples.lost.load(Ordering::Relaxed)
            );
            if let Some(handle) = publisher {
                let first_rx_ms = (samples.first_rx_us.load(Ordering::Acquire)
                    - t.duration_since(epoch).as_micros() as u64)
                    as f64
                    / 1000.0;
                println!("MDNS first_rx_ms={first_rx_ms:.3}");
                handle.shutdown();
            }
        } else {
            let s = samples.clone();
            owner.set_datagram_handler(Some(Arc::new(move |_, _, p| {
                s.audio.lock().unwrap().push(
                    epoch.elapsed().as_micros() as u64
                        - u64::from_le_bytes(p[..8].try_into().unwrap()),
                );
            })));
            let a_bulk = crate::bulk::tests::discard_node(a.id, &ka, joined.member_psk);
            let b_bulk = crate::bulk::tests::discard_node(b.id, &kb, joined.member_psk);
            let token = b_bulk.register_peer(a.id, member.local_addr(), Some(*ka.noise_public()));
            let bulk_addr = radio.tcp(b_bulk.local_addr(), false).await;
            a_bulk.register_peer(b.id, bulk_addr, Some(*kb.noise_public()));
            a_bulk.set_peer_endpoint(b.id, bulk_addr.port(), token);
            a_bulk.set_peer_link(peer.clone());
            if profile == Profile::Clean {
                let meter = Meter::start(&radio);
                sleep(idle_window).await;
                meter.print("idle", &radio);
            }
            // Three full W2 stall periods give fast and slow transfers the same exposure.
            let fixed_window = std::env::var_os("SEAM_PRIORITY_WINDOW").is_some();
            let holdout = std::env::var_os("SEAM_WINDOW_HOLDOUT").is_some();
            let control_period = if holdout { 37 } else { 25 };
            for loaded in [false, true] {
                if idle_only {
                    break;
                }
                radio.align_window().await;
                let bulk = a_bulk.clone();
                let size = if profile == Profile::Clean {
                    8 << 20
                } else if holdout {
                    4 << 20
                } else {
                    2 << 20
                };
                let done = Arc::new(AtomicBool::new(false));
                let finished = done.clone();
                let stop_bulk = Arc::new(AtomicBool::new(false));
                let stop = stop_bulk.clone();
                let transfer = loaded.then(|| {
                    a_bulk.runtime_handle().spawn(async move {
                        let start = Instant::now();
                        for transfer_id in 1.. {
                            bulk.send_files(
                                b.id,
                                transfer_id,
                                transfer_id,
                                "bench".into(),
                                vec![crate::OutboundFileSpec {
                                    rel_path: "bench".into(),
                                    is_dir: false,
                                    size,
                                    source: Some(crate::OutboundFileSource::Synthetic {
                                        len: size,
                                        seed: 17,
                                    }),
                                }],
                                None,
                            )
                            .await
                            .unwrap();
                            if !fixed_window || stop.load(Ordering::Acquire) {
                                let seconds = start.elapsed().as_secs_f64();
                                let mb_s = (size * transfer_id) as f64 / seconds / 1e6;
                                println!("VERIFIED {profile:?} files={transfer_id} seconds={seconds:.3} payload_mb_s={mb_s:.3}");
                                break;
                            }
                        }
                        finished.store(true, Ordering::Release);
                    })
                });
                let meter = Meter::start(&radio);
                let tx = peer.clone();
                TRACE_FOCUS.store(true, Ordering::Relaxed);
                let bulk = a_bulk.clone();
                let producer = std::thread::spawn(move || {
                    let start = Instant::now();
                    let mut i = 0_u64;
                    let mut late_us = Vec::new();
                    loop {
                        if fixed_window {
                            if start.elapsed() >= Duration::from_millis(4200) {
                                break;
                            }
                        } else if done.load(Ordering::Acquire) || (!loaded && i >= 2000) {
                            break;
                        }
                        assert!(i < 120_000, "bulk transfer timed out");
                        let due = start + Duration::from_millis(i);
                        let wait = due.saturating_duration_since(Instant::now());
                        if !wait.is_zero() {
                            std::thread::sleep(wait);
                        }
                        late_us.push(due.elapsed().as_micros() as u64);
                        let ts = epoch.elapsed().as_micros() as u64;
                        tx.send_motion(motion(i + 1, ts)).unwrap();
                        if i.is_multiple_of(10) {
                            let mut frame = [0; 140];
                            frame[..8].copy_from_slice(&ts.to_le_bytes());
                            tx.send_datagram(DatagramLane::Audio, &frame).unwrap();
                            bulk.notify_input_activity();
                        }
                        if i.is_multiple_of(control_period) {
                            tx.send(Message::Focus {
                                host: b.id,
                                driver: a.id,
                                epoch: ts,
                            })
                            .unwrap();
                            tx.send(Message::Layout(seam_proto::Layout::new(ts, a.id, vec![])))
                                .unwrap();
                            tx.send(Message::ClipboardOffer(seam_proto::ClipboardMeta {
                                seq: ts,
                                origin: a.id,
                                kind: seam_proto::ClipboardKind::Files,
                                summary_name: "bench".to_string(),
                                total_bytes: size,
                                file_count: 1,
                            }))
                            .unwrap();
                        }
                        i += 1;
                    }
                    (i as f64 / start.elapsed().as_secs_f64(), late_us)
                });
                let (hz, late_us) = tokio::task::spawn_blocking(|| producer.join().unwrap())
                    .await
                    .unwrap();
                stop_bulk.store(true, Ordering::Release);
                let late_ms = LatencySummary::from_samples(&late_us).p99_us / 1000.0;
                println!("SOURCE {profile:?} loaded={loaded} capture_hz={hz:.1} late_p99_ms={late_ms:.3}");
                meter.print(if loaded { "loaded" } else { "input" }, &radio);
                radio.print_control_waits(loaded, meter.at);
                let bulk_ms = if let Some(h) = transfer {
                    h.await.unwrap();
                    ms(meter.at.elapsed())
                } else {
                    0.0
                };
                sleep(Duration::from_millis(150)).await;
                let q = owner.peer_sender(a.id).unwrap().link_quality();
                TRACE_FOCUS.store(false, Ordering::Relaxed);
                for (name, marks, received) in [
                    ("FOCUS", &FOCUS, &samples.control),
                    ("LAYOUT", &LAYOUT, &samples.layout),
                    ("OFFER", &OFFER, &samples.meta),
                ] {
                    let expected = received.lock().unwrap().len();
                    print_control_stages(name, marks, profile, loaded, expected);
                }
                if loaded {
                    let waits = std::mem::take(&mut *BULK_WAITS.lock().unwrap());
                    let totals: [f64; 3] = std::array::from_fn(|i| {
                        waits.iter().map(|w| w[i]).sum::<u64>() as f64 / 1000.0
                    });
                    println!("BULK {profile:?} paced_frames={} flush_ms={:.1} requested_ms={:.1} oversleep_ms={:.1}", waits.len(), totals[0], totals[1], totals[2]);
                }
                let truth = radio.drops[0].load(Ordering::Relaxed) as f64 * 100.0
                    / radio.input[0].load(Ordering::Relaxed) as f64;
                let [motion, audio, focus, layout, meta] = [
                    &samples.motion,
                    &samples.audio,
                    &samples.control,
                    &samples.layout,
                    &samples.meta,
                ]
                .map(|v| {
                    LatencySummary::from_samples(&std::mem::take(&mut *v.lock().unwrap())).p99_us
                        / 1000.0
                });
                println!("LANES {profile:?} loaded={loaded} motion={motion:.2} audio={audio:.2} focus={focus:.2} layout={layout:.2} meta={meta:.2} bulk_ms={bulk_ms:.1} rtt={:?} jitter={:?} loss={:.2} truth={truth:.2}",q.rtt_ms,q.jitter_ms,q.loss_pct);
            }
            assert_eq!(samples.lost.load(Ordering::Relaxed), 0);
            a_bulk.shutdown();
            b_bulk.shutdown();
        }
        member.shutdown();
        owner.shutdown();
        input_trace::LOOPBACK_RELAY_PORT.store(0, Ordering::Release);
    }
}

/// Run two release test executables (one per version) with the same fresh rendezvous
/// path. Start the owner first and set SEAM_INTEROP_MEMBER for the second process.
#[tokio::test]
#[ignore = "requires a second version's loopback peer"]
async fn mixed_version_peer() {
    let ready = std::env::var_os("SEAM_INTEROP_READY").expect("rendezvous path");
    let member = std::env::var_os("SEAM_INTEROP_MEMBER").is_some();
    let owner_host = test_host(2, "Owner", Os::MacOs);
    let member_host = test_host(1, "Member", Os::Windows);
    let key = NodeIdentity::generate();
    let secret = crate::SpaceSecret::from_code("TEST1-CODE2").unwrap();
    let (host, membership, remote, dial) = if member {
        let addr = std::fs::read_to_string(&ready).unwrap().parse().unwrap();
        let joined = crate::try_join_addr(addr, member_host.clone(), &key, secret.psk())
            .await
            .unwrap();
        let membership = SpaceMembership {
            space_state: joined.space_state.clone(),
            member_psk: joined.member_psk,
            join_psk: None,
            join_code_tag_hex: None,
            is_owner: false,
        };
        (member_host, membership, owner_host.id, Some(addr))
    } else {
        let membership = test_solo_owner_membership(&owner_host, &key, &secret);
        (owner_host, membership, member_host.id, None)
    };
    let local = host.id;
    let (node, mut events) = NetNode::start(loopback_config(host, key, membership))
        .await
        .unwrap();
    if let Some(addr) = dial {
        assert_eq!(node.connect_manual_wait(addr).await.unwrap(), remote);
    } else {
        std::fs::write(ready, node.local_addr().to_string()).unwrap();
    }
    until(|| node.is_peer_udp_active(remote)).await;
    let sender = node.peer_sender(remote).unwrap();
    let send_layout = || {
        sender
            .send(Message::Layout(seam_proto::Layout::new(25, local, vec![])))
            .unwrap()
    };
    if member {
        send_layout();
    }
    timeout(Duration::from_secs(12), async {
        while let Some(ev) = events.recv().await {
            if let NetEvent::Message {
                message: Message::Layout(layout),
                ..
            } = ev
            {
                assert_eq!(layout.version, 25);
                return;
            }
        }
        panic!("connection closed before layout arrived");
    })
    .await
    .unwrap();
    if !member {
        send_layout();
        until(|| node.peer_sender(remote).is_none()).await;
    }
    node.shutdown();
}
