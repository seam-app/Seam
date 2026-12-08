//! Opt-in loopback transfer matrix. Uses normal encrypted lanes and a verified discard sink.
use std::{fs, sync::atomic::AtomicBool, thread};

use super::*;
use crate::{DatagramLane, LatencySummary, NetNode, PeerHandle};

pub(super) struct Probes {
    epoch: Instant,
    motion: Mutex<Vec<u64>>,
    last_motion: AtomicU64,
    audio: Mutex<Vec<u64>>,
}

impl Probes {
    pub(super) fn new() -> Self {
        Self {
            epoch: Instant::now(),
            motion: Mutex::default(),
            last_motion: AtomicU64::new(0),
            audio: Mutex::default(),
        }
    }

    fn now(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    pub(super) fn record_motion(&self, motion: seam_proto::Motion) {
        let latency = self.now() - motion.epoch;
        #[cfg(feature = "input-bench")]
        crate::input_trace::mark(crate::input_trace::Stage::Inject, motion.seq);
        self.motion.lock().unwrap().push(latency);
        self.last_motion.store(motion.seq, Ordering::Release);
    }
}

pub(super) async fn run(
    bulk: &Arc<BulkNode>,
    receiver: &NetNode,
    peer: PeerHandle,
    probes: Arc<Probes>,
    large_size: u64,
    received: &AtomicU64,
) {
    let audio = Arc::clone(&probes);
    receiver.set_datagram_handler(Some(Arc::new(move |_, _, payload| {
        let latency = audio.now() - u64::from_le_bytes(payload[..8].try_into().unwrap());
        audio.audio.lock().unwrap().push(latency);
    })));
    let dir = std::env::temp_dir().join(format!("seam-transfer-bench-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&dir).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    for (name, count, size) in [("large", 1, large_size), ("small", 1024, 64 * 1024)] {
        let mut files = Vec::new();
        for i in 0..count {
            let rel_path = format!("{name}-{i}.bin");
            let path = dir.join(&rel_path);
            fs::File::create(&path).unwrap().set_len(size).unwrap();
            files.push(OutboundFileSpec {
                rel_path,
                is_dir: false,
                size,
                source: Some(OutboundFileSource::Disk(path)),
            });
        }
        for loaded in [false, true] {
            // Let the previous case's interactive hold expire.
            tokio::time::sleep(Duration::from_millis(550)).await;
            probes.motion.lock().unwrap().clear();
            probes.last_motion.store(0, Ordering::Relaxed);
            probes.audio.lock().unwrap().clear();
            let done = Arc::new(AtomicBool::new(false));
            #[cfg(feature = "input-bench")]
            let trace = loaded && std::env::var_os("SEAM_TRANSFER_TRACE").is_some();
            let progress: Option<OutboundProgressFn> = None;
            #[cfg(feature = "input-bench")]
            let (progress, file_marks) = if trace {
                crate::input_trace::start(8192);
                let marks = Arc::new(Mutex::new(Vec::new()));
                let writer = Arc::clone(&marks);
                let cb: OutboundProgressFn = Box::new(move |bytes, _| {
                    writer.lock().unwrap().push((Instant::now(), bytes));
                });
                (Some(cb), Some(marks))
            } else {
                (progress, None)
            };
            let traffic = loaded.then(|| {
                let done = Arc::clone(&done);
                let probes = Arc::clone(&probes);
                let peer = peer.clone();
                let bulk = Arc::clone(bulk);
                thread::spawn(move || {
                    let _timer = crate::priority::ScopedTimerResolution::acquire_1ms();
                    let start = Instant::now();
                    let mut tick = 0;
                    while !done.load(Ordering::Relaxed) {
                        bulk.notify_input_activity();
                        peer.send_motion(seam_proto::Motion {
                            epoch: probes.now(),
                            seq: tick + 1,
                            cum_dx: tick as f64,
                            cum_dy: 0.0,
                        })
                        .unwrap();
                        if tick % 10 == 0 {
                            let mut frame = [0u8; 140];
                            frame[..8].copy_from_slice(&probes.now().to_le_bytes());
                            peer.send_datagram(DatagramLane::Audio, &frame).unwrap();
                        }
                        tick += 1;
                        let deadline = start + Duration::from_millis(tick);
                        if let Some(delay) = deadline.checked_duration_since(Instant::now()) {
                            thread::sleep(delay);
                        }
                    }
                    tick
                })
            });
            let b = Arc::clone(bulk);
            let to = peer.host_id();
            let batch = files.clone();
            let initial = received.load(Ordering::Relaxed);
            let start = Instant::now();
            let result = bulk
                .runtime_handle()
                .spawn(async move { b.send_files(to, 1, 1, name.into(), batch, progress).await })
                .await
                .unwrap();
            let elapsed = start.elapsed();
            done.store(true, Ordering::Relaxed);
            let sent = traffic.map(|t| t.join().unwrap()).unwrap_or(0);
            result.unwrap();
            assert_eq!(received.load(Ordering::Relaxed) - initial, size * count);
            if loaded {
                // The final coalesced datagram may still be waiting on its TX deadline when
                // the bulk ACK arrives. Include its latency without charging it to throughput.
                timeout(Duration::from_secs(1), async {
                    while probes.last_motion.load(Ordering::Acquire) != sent
                        || probes.audio.lock().unwrap().len() < sent.div_ceil(10) as usize
                    {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("loopback probes did not drain");
            }
            let mut samples = std::mem::take(&mut *probes.motion.lock().unwrap());
            let input = LatencySummary::from_samples(&samples);
            let rank = samples.len().saturating_sub(1) * 999 / 1000;
            let p999 = (!samples.is_empty()).then(|| *samples.select_nth_unstable(rank).1);
            let sound = LatencySummary::from_samples(&probes.audio.lock().unwrap());
            println!(
                "{name} loaded={loaded} MB/s={:.2} input={input:?} audio={sound:?} ticks={sent} motion_p999_us={p999:?}",
                (size * count) as f64 / 1e6 / elapsed.as_secs_f64()
            );
            if loaded {
                assert!(sound.samples > 0 && input.samples > 0);
            }
            #[cfg(feature = "input-bench")]
            if let Some(marks) = file_marks {
                print_slowest_motion(start, &marks.lock().unwrap());
            }
        }
    }
}

#[cfg(feature = "input-bench")]
fn print_slowest_motion(start: Instant, progress: &[(Instant, u64)]) {
    use crate::input_trace::{self, Stage};
    let marks = input_trace::finish();
    let at = |stage: Stage, seq| {
        let events = &marks[stage as usize];
        events
            .binary_search_by_key(&seq, |(n, _)| *n)
            .ok()
            .map(|i| events[i].1)
    };
    let slowest = marks[Stage::Inject as usize]
        .iter()
        .filter_map(|&(seq, callback)| {
            let enqueue = at(Stage::Enqueue, seq)?;
            Some((callback - enqueue, seq, enqueue, callback))
        })
        .max();
    if let Some((total, seq, enqueue, callback)) = slowest {
        let (Some(encode), Some(send), Some(receive)) = (
            at(Stage::Encode, seq),
            at(Stage::Send, seq),
            at(Stage::Receive, seq),
        ) else {
            println!("motion seq={seq} total={total:?} has incomplete UDP timestamps");
            return;
        };
        println!("motion seq={seq} at={:?} total={total:?} enqueue_to_encode={:?} encode_to_send={:?} send_to_receive={:?} receive_to_callback={:?}",
            enqueue.saturating_duration_since(start), encode - enqueue, send - encode,
            receive - send, callback - receive);
        let (before, after) = progress.split_at(progress.partition_point(|&(at, _)| at <= enqueue));
        println!(
            "bulk progress around enqueue (bytes, time from enqueue): previous={:?} next={:?}",
            before.last().map(|&(at, bytes)| (bytes, enqueue - at)),
            after.first().map(|&(at, bytes)| (bytes, at - enqueue))
        );
    }
}
