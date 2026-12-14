//! Headless glass-to-glass bench. Run with `cargo test --release -p seam-audio
//! glass_to_glass -- --ignored --nocapture` (only this ignored test).

mod field;
mod quality;
pub(crate) use quality::record_deadline;

use super::*;
use crate::codec::AudioEncoder;
use crate::mixer::AudioMixer;
use crate::mock::MockAudioBackend;
use crate::packet::{AudioPacket, FLAG_FEC_ENABLED};
use crate::{DEFAULT_BITRATE_BPS, FRAME_MS, MAX_OPUS_PACKET_BYTES};
use seam_net::{
    create_initial_space_state, generate_member_psk, space_state_admit_member, DatagramLane,
    LatencySummary, NetConfig, NetNode, NodeIdentity, SpaceMembership,
};
use seam_proto::{HostId, HostInfo, Os};
use std::time::Instant;

const TRACE_FRAMES: usize = 500;
const CLICK_EVERY: usize = 500 / FRAME_MS;
const RUN_FRAMES: usize = 600_000 / FRAME_MS;
const FRAME_US: f64 = (FRAME_MS * 1000) as f64;

fn host(id: u128) -> HostInfo {
    HostInfo {
        id: HostId::from_u128(id),
        name: format!("Audio bench {id}"),
        os: Os::Windows,
        displays: Vec::new(),
    }
}

#[derive(Clone)]
struct TraceFrame {
    packet: AudioPacket,
    encode_us: f64,
    net_us: f64,
    mix_us: f64,
}

const IN_FLIGHT: usize = 8;

struct Loopback {
    src: NetNode,
    sink: NetNode,
    peer: seam_net::PeerHandle,
    rx: flume::Receiver<(Instant, AudioPacket)>,
    _events: [tokio::sync::mpsc::Receiver<seam_net::NetEvent>; 2],
}

async fn loopback_peers() -> Loopback {
    let (a, b) = (host(1), host(2));
    let (id_a, id_b) = (NodeIdentity::generate(), NodeIdentity::generate());
    let space = create_initial_space_state(&a, "Audio bench".into(), false, &id_a);
    let space = space_state_admit_member(&space, &b, *id_b.noise_public(), &id_a).unwrap();
    let psk = generate_member_psk();
    let config = |host, identity, is_owner| {
        let membership = SpaceMembership {
            space_state: space.clone(),
            member_psk: psk,
            join_psk: None,
            join_code_tag_hex: None,
            is_owner,
        };
        NetConfig {
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            port: 0,
            enable_mdns: false,
            ..NetConfig::new(host, identity, membership)
        }
    };
    let (src, _events_a) = NetNode::start(config(a, id_a, true)).await.unwrap();
    let (sink, _events_b) = NetNode::start(config(b, id_b, false)).await.unwrap();
    let (tx, rx) = flume::bounded(IN_FLIGHT);
    sink.set_datagram_handler(Some(Arc::new(move |_, lane, bytes| {
        let arrived = Instant::now();
        assert_eq!(lane, DatagramLane::Audio);
        tx.send((arrived, AudioPacket::decode(&bytes).unwrap()))
            .unwrap();
    })));
    src.connect_manual(sink.local_addr());
    let peer = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(peer) = src.peer_sender(HostId::from_u128(2)) {
                if peer.is_udp_active() {
                    break peer;
                }
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    Loopback {
        src,
        sink,
        peer,
        rx,
        _events: [_events_a, _events_b],
    }
}

fn stimuli() -> ([f32; FRAME_FLOATS], [f32; FRAME_FLOATS]) {
    // A quiet 400 Hz pilot keeps the stream above the daemon's digital silence threshold.
    let mut pilot = [0.0; FRAME_FLOATS];
    for (s, stereo) in pilot.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        stereo.fill((std::f32::consts::TAU * s as f32 / 120.0).sin() * 0.002);
    }
    let mut click = pilot;
    click[..16].fill(0.85);
    (pilot, click)
}

/// Capture and deliver every frame once, then play the received packets on each clock pair.
async fn capture_trace(airtime_rate: Option<u32>) -> Vec<TraceFrame> {
    let Loopback {
        src,
        sink,
        peer,
        rx,
        _events,
    } = loopback_peers().await;
    let (capture, backend) = MockAudioBackend::with_handle();
    let bitrate = std::env::var("SEAM_AUDIO_BENCH_BITRATE")
        .map_or(DEFAULT_BITRATE_BPS, |v| v.parse().unwrap());
    let mut encoder = AudioEncoder::new(bitrate).unwrap();
    if let Ok(hint) = std::env::var("SEAM_AUDIO_BENCH_LOSS_HINT") {
        encoder.set_loss_hint(hint.parse().unwrap());
    }
    let mut radio = quality::Radio::default();
    let mut seq = 0u32;
    let mut accum = Vec::with_capacity(FRAME_FLOATS);
    let (timings, times) = flume::bounded(IN_FLIGHT);
    let _stream = backend
        .start_capture(
            false,
            Box::new(move |chunk| {
                accum.extend_from_slice(chunk);
                if accum.len() == FRAME_FLOATS {
                    if let Some(rate) = airtime_rate {
                        encoder.set_bench_bitrate(radio.bitrate(seq as usize, 0, rate));
                    }
                    let begin = Instant::now();
                    let mut wire = [0; MAX_OPUS_PACKET_BYTES];
                    let n = encoder
                        .encode_frame(accum.as_slice().try_into().unwrap(), &mut wire)
                        .unwrap();
                    if airtime_rate.is_some() {
                        radio.send(seq as usize, n);
                    }
                    let packet = AudioPacket {
                        flags: FLAG_FEC_ENABLED,
                        stream_id: 1,
                        seq,
                        timestamp_ms: seq * FRAME_MS as u32,
                        payload: wire[..n].to_vec(),
                    }
                    .encode()
                    .unwrap();
                    let sent = Instant::now();
                    peer.send_datagram(DatagramLane::Audio, &packet).unwrap();
                    timings.send((begin, sent)).unwrap();
                    seq += 1;
                    accum.clear();
                }
            }),
        )
        .unwrap();
    let mut trace = Vec::with_capacity(RUN_FRAMES);
    let mut mixer = AudioMixer::new();
    let epoch = Instant::now();
    let (pilot, click) = stimuli();
    for batch in (0..RUN_FRAMES).step_by(IN_FLIGHT) {
        let end = (batch + IN_FLIGHT).min(RUN_FRAMES);
        for seq in batch..end {
            let pcm = if seq.is_multiple_of(CLICK_EVERY) {
                &click
            } else {
                &pilot
            };
            for chunk in pcm.chunks(FRAME_FLOATS / 2) {
                assert!(capture.push_capture_pcm(chunk));
            }
        }
        for i in batch..end {
            let (begin, sent) = times.recv().unwrap();
            let (arrived, packet) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(packet.seq, i as u32);
            let now = epoch + Duration::from_millis((i * FRAME_MS) as u64);
            mixer.push_packet(HostId::from_u128(1), packet.clone(), now);
            let mix = Instant::now();
            mixer.mix_frame(&mut [0.0; FRAME_FLOATS], now);
            let mix_us = mix.elapsed().as_secs_f64() * 1e6;
            trace.push(TraceFrame {
                packet,
                encode_us: (sent - begin).as_secs_f64() * 1e6,
                net_us: (arrived - sent).as_secs_f64() * 1e6,
                mix_us,
            });
        }
    }
    src.shutdown();
    sink.shutdown();
    trace
}

/// Pin wall-clock costs across A/B runs. PCM, UDP, decoder and mixer still run on every run.
/// A fresh path records the full run; an existing path replays those timings.
fn paired_timings(trace: &mut [TraceFrame]) {
    for (name, get) in [
        (
            "encode",
            (|f: &TraceFrame| f.encode_us) as fn(&TraceFrame) -> f64,
        ),
        ("UDP", |f| f.net_us),
        ("decode/mix", |f| f.mix_us),
    ] {
        let s = summary(
            &trace
                .iter()
                .map(|f| get(f).round() as u64)
                .collect::<Vec<_>>(),
        );
        println!(
            "fresh {name} p50/p99/max: {} / {} / {} us",
            s.p50_us, s.p99_us, s.max_us
        );
    }
    let Some(path) = std::env::var_os("SEAM_AUDIO_BENCH_TIMINGS") else {
        return;
    };
    match std::fs::read_to_string(&path) {
        Ok(contents) => {
            assert!([TRACE_FRAMES, RUN_FRAMES].contains(&contents.lines().count()));
            for (frame, line) in trace.iter_mut().zip(contents.lines().cycle()) {
                let mut fields = line.split_whitespace().map(|v| v.parse::<f64>().unwrap());
                frame.encode_us = fields.next().unwrap();
                frame.net_us = fields.next().unwrap();
                frame.mix_us = fields.next().unwrap();
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Write;
            let mut file = std::fs::File::create_new(path).unwrap();
            for frame in trace {
                writeln!(
                    file,
                    "{} {} {}",
                    frame.encode_us, frame.net_us, frame.mix_us
                )
                .unwrap();
            }
        }
        Err(e) => panic!("read paired timings: {e}"),
    }
}

struct Arrival {
    us: f64,
    seq: usize,
}

#[derive(Clone, Copy)]
struct Click {
    mix_us: f64,
    ready_us: f64,
    estimate_us: f64,
}

fn injected_delay(seq: usize, impaired: bool) -> f64 {
    if !impaired {
        return 0.0;
    }
    // Fixed seed. Occasional 16 ms spikes reorder one packet.
    let slot = seq * FRAME_MS / 10;
    let jitter = (slot as u32).wrapping_mul(2654435761) % 4000;
    f64::from(jitter) + if slot % 137 == 39 { 16_000.0 } else { 0.0 }
}

fn lost(seq: usize, impaired: bool) -> bool {
    impaired && (171..=172).contains(&(seq * FRAME_MS / 10 % 503))
}

#[derive(Clone, Copy, PartialEq)]
enum Link {
    Clean,
    Scan,
    /// The first scan of `Scan` only: one 100 ms hold and four missed device periods.
    ScanOnce,
    /// `W2` for the first minute, a clean link afterwards.
    W2Once,
    /// Per-second jitter and clustered stalls drawn from the shares measured on the
    /// owner's link (2026-12-09, one direction, no audio flowing). `true` is a busy hour.
    Owner(bool),
    JitterLoss,
    W1,
    W2(WakeSchedule),
    W3,
    Burst(usize),
}

// Spread the loss positions within each block so the 500 ms click train samples them.
fn noise(slot: usize) -> u32 {
    let mut n = (slot as u32).wrapping_add(1).wrapping_mul(0x9e37_79b9);
    n = (n ^ (n >> 16)).wrapping_mul(0x85eb_ca6b);
    n ^ (n >> 13)
}

/// `(delay spread in us, start of the hold within the second in us)` for each second of
/// a run. Quiet seconds: 76% under 5 ms, 15% 5-10 ms, 6.5% 10-20 ms, 2.5% 20-40 ms.
/// Episodes start about every 240 s (60 s in a busy hour) and last about 25 s; 70% of
/// their seconds hold traffic for 40-60 ms (25%), 60-100 ms (48%), 100-200 ms (11%) or
/// 200-300 ms (16%). Only these shares come from the measured link, not its rows.
fn owner_seconds(busy: bool) -> &'static [(u32, u32)] {
    static TABLES: std::sync::OnceLock<[Vec<(u32, u32)>; 2]> = std::sync::OnceLock::new();
    let build = |busy: bool| {
        let mut episode = false;
        (0..RUN_FRAMES * FRAME_MS / 1000)
            .map(|second| {
                let roll = |salt: usize| noise(second * 8 + salt + usize::from(busy) * 80_000);
                let start = if busy { 60 } else { 240 };
                episode = if episode {
                    roll(0) % 25 != 0
                } else {
                    second >= 20 && roll(0) % start == 0
                };
                let (low, high) = if episode && roll(1) % 100 < 70 {
                    match roll(2) % 100 {
                        0..25 => (40_000, 60_000),
                        25..73 => (60_000, 100_000),
                        73..84 => (100_000, 200_000),
                        _ => (200_000, 300_000),
                    }
                } else {
                    match roll(2) % 1000 {
                        0..760 => (0, 5_000),
                        760..910 => (5_000, 10_000),
                        910..975 => (10_000, 20_000),
                        _ => (20_000, 40_000),
                    }
                };
                let spread = low + roll(3) % (high - low);
                (spread, roll(4) % (1_000_000 - spread.min(900_000)))
            })
            .collect()
    };
    &TABLES.get_or_init(|| [build(false), build(true)])[usize::from(busy)]
}

#[derive(Clone, Copy, PartialEq)]
struct WakeSchedule {
    seed: usize,
    first_ms: u32,
    period_ms: u32,
}

const W2: Link = Link::W2(WakeSchedule {
    seed: 0,
    first_ms: 3563,
    period_ms: 10037,
});

impl Link {
    fn burst_seed(self) -> usize {
        match self {
            Self::Burst(seed) => seed,
            Self::W2(schedule) => schedule.seed,
            _ => 0,
        }
    }

    fn lost(self, seq: usize) -> bool {
        match self {
            Self::Clean | Self::Scan | Self::ScanOnce => false,
            Self::W2Once => seq < 60_000 / FRAME_MS && W2.lost(seq),
            Self::Owner(_) => seq % 500 == noise(seq / 500) as usize % 500,
            Self::JitterLoss => lost(seq, true),
            Self::W1 => seq % 200 == noise(seq / 200) as usize % 200,
            Self::W2(schedule) => seq % 50 == noise((seq / 50) ^ schedule.seed) as usize % 50,
            Self::W3 | Self::Burst(_) => {
                let seed = self.burst_seed();
                let block = seq / 80;
                let start = 1 + noise(block ^ seed) as usize % 74;
                (start..start + 3 + block % 3).contains(&(seq % 80))
            }
        }
    }

    fn arrival(self, seq: usize, nominal_us: f64) -> f64 {
        let jitter = noise(seq ^ self.burst_seed());
        match self {
            Self::Clean => nominal_us,
            Self::ScanOnce => {
                if (75_250_000.0..75_350_000.0).contains(&nominal_us) {
                    75_350_000.0
                } else {
                    nominal_us
                }
            }
            Self::Owner(busy) => {
                let second = ((nominal_us / 1e6) as usize).min(RUN_FRAMES * FRAME_MS / 1000 - 1);
                let (spread, offset) = owner_seconds(busy)[second];
                if spread < 40_000 {
                    return nominal_us + f64::from(jitter % (spread + 1));
                }
                // One hold per stalled second: everything reaching the link during it
                // is released together at its end.
                let us = nominal_us + f64::from(jitter % 3_001);
                let start = second as f64 * 1e6 + f64::from(offset);
                let end = start + f64::from(spread);
                if (start..end).contains(&us) {
                    end + (us - start) / 50.0
                } else {
                    us
                }
            }
            Self::W2Once => {
                if nominal_us < 60e6 {
                    W2.arrival(seq, nominal_us)
                } else {
                    nominal_us
                }
            }
            Self::Scan => {
                let phase = (nominal_us - 75_250_000.).rem_euclid(60e6);
                if nominal_us >= 75_250_000. && phase < 100_000. {
                    nominal_us + 100_000. - phase
                } else {
                    nominal_us
                }
            }
            Self::JitterLoss => nominal_us + injected_delay(seq, true),
            Self::W1 => nominal_us + f64::from(jitter % 10_001),
            Self::W2(schedule) => {
                // 400 ms of bad jitter every two seconds. Hold all traffic reaching
                // the sleeping radio until the same wake, including reordered packets.
                let span = if seq % 200 < 40 { 30_001 } else { 3_001 };
                let us = nominal_us + f64::from(jitter % span);
                let until_wake = (f64::from(schedule.first_ms) * 1000.0 - us)
                    .rem_euclid(f64::from(schedule.period_ms) * 1000.0);
                if until_wake <= 100_000.0 {
                    us + until_wake
                } else {
                    us
                }
            }
            Self::W3 | Self::Burst(_) => {
                // 40 ms RTT. Delay one packet per 25 by another 15 ms.
                nominal_us
                    + 20_000.0
                    + f64::from(jitter % 4_001)
                    + if seq % 25
                        == noise((seq / 25) ^ self.burst_seed().rotate_left(7)) as usize % 25
                    {
                        15_000.0
                    } else {
                        0.0
                    }
            }
        }
    }
}

/// Optimistic admission test for changing Opus duration. Give feedback zero transport
/// delay and grant the decoder all delivered packets before deciding on FEC. A controller
/// that already loses more PCM under these assumptions cannot pass the impaired-link gate.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "adaptive packet-duration experiment; use release mode"]
async fn adaptive_duration_loss_transition() {
    use opus1::{Application, Bitrate, Channels, InbandFec, OpusDecoder, OpusEncoder, SampleRate};
    const SHORT: u8 = 8; // Trial flag only.
    let pair = loopback_peers().await;
    let mut pcm = [0.0; FRAME_FLOATS];
    for (i, s) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        s.fill((std::f32::consts::TAU * i as f32 / 120.0).sin() * 0.2);
    }
    for sudden in [false, true] {
        for adaptive in [false, true] {
            let mut enc =
                OpusEncoder::new(SampleRate::Hz48000, Channels::Stereo, Application::Audio)
                    .unwrap();
            enc.set_bitrate(Bitrate::BitsPerSecond(
                DEFAULT_BITRATE_BPS.try_into().unwrap(),
            ));
            enc.set_inband_fec(InbandFec::On);
            enc.set_packet_loss_perc(10).unwrap();
            enc.set_complexity(6).unwrap();
            let mut dec = OpusDecoder::new(SampleRate::Hz48000, Channels::Stereo).unwrap();
            let mut wire = [0; MAX_OPUS_PACKET_BYTES];
            let mut out = [0.0; FRAME_FLOATS];
            let mut missing = Vec::new();
            let (mut plc_ms, mut fec_ms, mut short_ms) = (0, 0, 0);
            let mut regular_since = 0;
            let mut time = 0;
            while time < 600_000 {
                let duration = if adaptive && time - regular_since >= 4000 {
                    5
                } else {
                    10
                };
                let samples = duration * 48;
                let flags = if duration == 5 {
                    short_ms += 5;
                    SHORT
                } else {
                    FLAG_FEC_ENABLED
                };
                let n = enc.encode(&pcm[..samples * 2], samples, &mut wire).unwrap();
                let packet = AudioPacket {
                    stream_id: 1,
                    seq: (time / 5) as u32,
                    timestamp_ms: time as u32,
                    flags,
                    payload: wire[..n].to_vec(),
                };
                pair.peer
                    .send_datagram(DatagramLane::Audio, &packet.encode().unwrap())
                    .unwrap();
                let (_, received) = pair.rx.recv_timeout(Duration::from_secs(2)).unwrap();
                let ms = if received.flags == SHORT { 5 } else { 10 };
                assert_eq!(ms, duration);
                // In the transition run, the first sign of impairment is an unannounced
                // 20 ms loss burst. Its first two 10 ms slots are 171 and 172 as usual.
                let impaired = !sudden || time >= 10_000;
                let seq = if sudden && impaired {
                    171 + (time - 10_000) / 10
                } else {
                    time / 10
                };
                if lost(seq, impaired) {
                    missing.push(ms);
                } else {
                    if !missing.is_empty() || injected_delay(seq, impaired) > 10_000.0 {
                        regular_since = time;
                    }
                    while let Some((&gap, rest)) = missing.split_first() {
                        if rest.is_empty() && received.has_fec() && gap == 10 {
                            dec.decode_fec(&received.payload, gap * 48, &mut out)
                                .unwrap();
                            fec_ms += gap;
                        } else {
                            dec.decode(&[], gap * 48, &mut out).unwrap();
                            plc_ms += gap;
                        }
                        missing.remove(0);
                    }
                    assert_eq!(
                        dec.decode(&received.payload, samples, &mut out).unwrap(),
                        samples
                    );
                }
                time += duration;
            }
            println!("sudden={sudden} adaptive={adaptive} short_ms={short_ms} explicit PLC ms={plc_ms} FEC ms={fec_ms}");
        }
    }
    pair.src.shutdown();
    pair.sink.shutdown();
}

fn summary(samples: &[u64]) -> LatencySummary {
    LatencySummary::from_samples(samples)
}

/// A wall-clock complement to the virtual DAC. Each pass uses the same three absolute
/// deadlines and 10 ms blocks. Register on the workers themselves, never on the test runner.
#[test]
#[ignore = "four interleaved eight-second mock streams; use release mode"]
fn paced_audio_deadlines() {
    const BLOCKS: usize = 800;
    let period = Duration::from_millis(FRAME_MS as u64);
    let wait = |at: Instant| std::thread::sleep(at.saturating_duration_since(Instant::now()));
    for prioritized in [false, true, true, false] {
        let register = || {
            if prioritized {
                assert!(crate::scheduling::prioritize_audio_thread());
            }
        };
        let epoch = Instant::now() + Duration::from_millis(100);
        let tick = |i: usize| epoch + period * i as u32;
        let (tx, rx) = flume::bounded(32);
        let ring = Arc::new(Mutex::new(PlaybackRing::new()));
        let (wake, decode, queued, depth, short) = std::thread::scope(|s| {
            s.spawn(|| {
                let mut enc = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
                let mut pcm = [0.0; FRAME_FLOATS];
                for (i, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
                    pair.fill((std::f32::consts::TAU * i as f32 / 120.0).sin() * 0.2);
                }
                let mut wire = [0; MAX_OPUS_PACKET_BYTES];
                register();
                for i in 0..BLOCKS {
                    wait(tick(i));
                    let n = enc.encode_frame(&pcm, &mut wire).unwrap();
                    let packet = AudioPacket {
                        stream_id: 1,
                        seq: i as u32,
                        timestamp_ms: (i * FRAME_MS) as u32,
                        flags: FLAG_FEC_ENABLED,
                        payload: wire[..n].to_vec(),
                    };
                    tx.try_send((packet, Instant::now())).unwrap();
                }
            });
            let mix = s.spawn(|| {
                let mut mixer = AudioMixer::new();
                let mut pcm = [0.0; FRAME_FLOATS];
                let mut wake = Vec::with_capacity(BLOCKS);
                let mut decode = Vec::with_capacity(BLOCKS);
                let mut queued = Vec::with_capacity(BLOCKS);
                register();
                for i in 0..BLOCKS {
                    let deadline = tick(i) + Duration::from_micros(2500);
                    wait(deadline);
                    let awake = Instant::now();
                    let commands = rx.len();
                    for (packet, arrival) in rx.try_iter() {
                        mixer.push_packet(HostId::from_u128(1), packet, arrival);
                    }
                    let begin = Instant::now();
                    crate::codec::DECODE_ELAPSED.set(Some(Duration::ZERO));
                    let active = mixer.mix_into(&mut pcm, begin) > 0;
                    let ready = Instant::now();
                    if active {
                        ring.lock().unwrap().push(&pcm, ready);
                    }
                    if i > 2 {
                        wake.push((awake - deadline).as_micros() as u64);
                        decode.push(crate::codec::DECODE_ELAPSED.get().unwrap().as_micros() as u64);
                        queued.push(commands as u64);
                    }
                }
                (wake, decode, queued)
            });
            let dac = s.spawn(|| {
                let mut pull = output_reader(Arc::clone(&ring), SAMPLE_RATE);
                let mut output = Vec::with_capacity(FRAME_FLOATS * 2);
                let mut depth = Vec::with_capacity(BLOCKS);
                let mut short = 0;
                register();
                for i in 0..BLOCKS {
                    wait(tick(i) + Duration::from_millis(5));
                    let pairs = ring.lock().unwrap().pcm.len() / 2;
                    let read = pull(FRAME_FLOATS / 2, &mut output);
                    if i > 2 {
                        depth.push(pairs as u64);
                        short += usize::from(read < FRAME_FLOATS / 2);
                    }
                }
                (depth, short)
            });
            let (wake, decode, queued) = mix.join().unwrap();
            let (depth, short) = dac.join().unwrap();
            (wake, decode, queued, depth, short)
        });
        for (name, values) in [
            ("wake us", &wake),
            ("Opus decode us", &decode),
            ("queued packets", &queued),
            ("FIFO pairs", &depth),
        ] {
            let stats = summary(values);
            println!(
                "priority={prioritized} {name} p50/p99/max: {} / {} / {} (short={short})",
                stats.p50_us, stats.p99_us, stats.max_us
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Playout {
    None,
    Mixer,
    ShortMixer,
    RandomMixer,
    /// One 32 ms mixer pause at 30 s, then nothing.
    MixerOnce,
    /// Seeded 5-50 ms mixer pauses during the first minute only.
    RandomMixerOnce,
    RandomDevice,
    /// 512-pair requests at 48 kHz, the usual Core Audio buffer.
    Request512,
    /// A 44.1 kHz device with 512-frame and with 10 ms (441-frame) requests.
    Request512At44,
    Request441At44,
    PartialDevice,
    FastDevice,
    FieldWindows,
    FieldMac,
}

// One seeded 5-50 ms scheduling pause every five seconds, away from the first click.
fn random_pause(us: f64, period: f64) -> f64 {
    let event = (us / 5e6) as u32;
    let seed = event.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    let start = (1100 + seed % 2700) as f64 * 1000.0;
    if (start..start + period).contains(&(us % 5e6)) {
        f64::from(5 + (seed >> 8) % 46) * 1000.0
    } else {
        0.0
    }
}

fn run(
    trace: &[TraceFrame],
    name: &str,
    sender_ppm: f64,
    receiver_ppm: f64,
    link: Link,
    playout: Playout,
) {
    run_with_copy(trace, name, sender_ppm, receiver_ppm, link, playout, None);
}

fn run_with_copy(
    trace: &[TraceFrame],
    name: &str,
    sender_ppm: f64,
    receiver_ppm: f64,
    link: Link,
    playout: Playout,
    copy_lag: Option<usize>,
) {
    if std::env::var("SEAM_AUDIO_BENCH_ONLY").is_ok_and(|filter| !name.contains(&filter)) {
        return;
    }
    let tx_period = FRAME_US / (1.0 + sender_ppm / 1e6);
    let rx_period = FRAME_US / (1.0 + receiver_ppm / 1e6);
    let arrival = |seq: usize| {
        let frame = &trace[seq];
        link.arrival(
            seq,
            (seq + 1) as f64 * tx_period + frame.encode_us + frame.net_us,
        )
    };
    let mut arrivals: Vec<_> = (0..RUN_FRAMES)
        .map(|seq| {
            if link.lost(seq) {
                f64::INFINITY
            } else {
                arrival(seq)
            }
        })
        .collect();
    let field = field::schedule(trace, playout, tx_period, link);
    if let Some(schedule) = &field {
        arrivals.clone_from(&schedule.arrivals);
    }
    let encode_at = |seq: usize| {
        field
            .as_ref()
            .map_or((seq + 1) as f64 * tx_period, |s| s.encode_at[seq])
    };
    let mut extra_bytes = 0;
    if let Some(lag) = copy_lag {
        // Model a second, full-quality payload in the carrier. Both payloads
        // share its fate. Deduplicate before queueing either copy at the sink.
        let mut feedback = quality::BurstFeedback::default();
        for carrier in lag..RUN_FRAMES {
            let sent = (carrier + 1) as f64 * tx_period + trace[carrier].encode_us;
            let seq = carrier - lag;
            let extra = trace[seq].packet.payload.len() + 2;
            if feedback.active(sent)
                && extra + trace[carrier].packet.payload.len() <= MAX_OPUS_PACKET_BYTES
            {
                extra_bytes += extra;
                if !link.lost(carrier) {
                    arrivals[seq] = arrivals[seq].min(arrival(carrier));
                }
            }
            if carrier >= 2
                && !link.lost(carrier)
                && link.lost(carrier - 1)
                && link.lost(carrier - 2)
            {
                feedback.report(arrival(carrier));
            }
        }
    }
    let arrival = |seq: usize| arrivals[seq];
    let mut deliveries: Vec<_> = arrivals
        .iter()
        .enumerate()
        .filter(|(_, us)| us.is_finite())
        .map(|(seq, &us)| Arrival { us, seq })
        .collect();
    let packet = |event: &Arrival| {
        let mut pkt = trace[event.seq].packet.clone();
        if let Some(schedule) = &field {
            (pkt.seq, pkt.timestamp_ms) = schedule.headers[event.seq];
            pkt.payload.clone_from(&schedule.payloads[event.seq]);
        }
        pkt
    };
    deliveries.sort_by(|a, b| a.us.total_cmp(&b.us));
    let mut deliveries = deliveries.into_iter().peekable();
    let epoch = Instant::now();
    if matches!(link, Link::Burst(_)) {
        quality::start_deadlines(epoch);
    }
    let at = |us| epoch + Duration::from_secs_f64(us / 1e6 * (1.0 + receiver_ppm / 1e6));
    let mut mixer = AudioMixer::new();
    // Drive the native FIFO, resampler and callback reader with a virtual device clock.
    let ring = Arc::new(Mutex::new(PlaybackRing::new()));
    let mut pcm = [0.0; FRAME_FLOATS];
    let mut active = false;
    let mut underruns = 0;
    let mut plc = 0;
    let mut priming_recoveries = 0;
    let mut fec = 0;
    let mut dropped = 0;
    let out_rate = if matches!(
        playout,
        Playout::PartialDevice
            | Playout::FastDevice
            | Playout::Request512At44
            | Playout::Request441At44
    ) {
        44_100
    } else {
        SAMPLE_RATE
    };
    let mut pull = timed_output_reader(Arc::clone(&ring), out_rate);
    let mut output = Vec::new();
    let mut callback_times = Vec::new();
    let mut callbacks = 0;
    let mut missed_device = 0;
    let mut pending_recovery = None;
    let mut recovery_us = Vec::new();
    let mut unresolved = 0;
    let mut clicks = vec![None; RUN_FRAMES / CLICK_EVERY];
    let mut mixed_click: Option<(usize, Click)> = None;
    let mut estimate_errors = Vec::new();
    let mut detected = vec![false; RUN_FRAMES / CLICK_EVERY];
    let mut echoes = 0;
    let mut separated = 0;
    let mut last_above = 0.0;
    let mut stages: [Vec<u64>; 8] = Default::default();
    let mut click_delay = vec![None; RUN_FRAMES / CLICK_EVERY];
    let mut minute_clicks: [Vec<u64>; 10] = Default::default();
    let mut first_minute = Vec::new();
    let mut last_minute = Vec::new();
    let mut second_minute = Vec::new();
    let paired = std::env::var_os("SEAM_AUDIO_BENCH_TIMINGS").is_some();
    let startup_control = std::env::var_os("SEAM_AUDIO_BENCH_STARTUP_CONTROL").is_some();
    let mut mix_times = Vec::with_capacity(RUN_FRAMES);
    let mut next_mix: f64 = 2500.0;
    let mut mix_deadline = next_mix;
    let mut next_callback = 5000.0;
    let mut write_at = f64::INFINITY;
    let end = RUN_FRAMES as f64 * tx_period;
    let mut worker_free: f64 = 0.0;
    let mut mix_started = epoch;
    let mut recover = false;
    let mut first_write = None;
    let mut first_short = None;
    let mut depths = Vec::with_capacity(RUN_FRAMES);
    let mut minute_depths: [(Vec<u64>, Vec<u64>); 10] = Default::default();
    crate::codec::FEC_WITHOUT_COPY.set(0);
    let (mut next_wake, wake_period) = match link {
        Link::W2(schedule) => (
            f64::from(schedule.first_ms) * 1000.0,
            f64::from(schedule.period_ms) * 1000.0,
        ),
        _ => (f64::INFINITY, f64::INFINITY),
    };
    let mut wake_recoveries = Vec::new();
    let mut wakes_over_budget = 0;
    let mut last_decoded = 0;
    while next_callback < end {
        if write_at.is_infinite() && active {
            let early_ticks = if startup_control {
                1
            } else {
                mixer.early_ticks()
            };
            let available = worker_free.max(mix_deadline - rx_period * f64::from(early_ticks));
            if available < next_mix && mixer.ready_to_mix() {
                next_mix = available;
            }
            while let Some(event) =
                deliveries.next_if(|event| event.us.max(available) < next_mix.min(next_callback))
            {
                mixer.push_packet(HostId::from_u128(1), packet(&event), at(event.us));
                if mixer.ready_to_mix() {
                    next_mix = event.us.max(available);
                    break;
                }
            }
        }
        if write_at <= next_callback {
            let mut fifo = ring.lock().unwrap();
            let playback_ms = fifo.push_mixed(
                &pcm,
                if startup_control {
                    0
                } else {
                    mixer.playback_lookahead()
                },
                recover,
                mix_started,
                at(write_at),
                mixer
                    .deadline()
                    .unwrap_or(at(write_at) + Duration::from_millis(150)),
            );
            if let Some((index, mut click)) = mixed_click.take() {
                click.estimate_us += playback_ms * 1000.0;
                clicks[index].get_or_insert(click);
            }
            first_write.get_or_insert(write_at);
            worker_free = write_at;
            active = true;
            next_mix = next_mix.max(write_at);
            write_at = f64::INFINITY;
        } else if write_at.is_infinite() && next_mix <= next_callback {
            while let Some(event) = deliveries.next_if(|event| event.us <= next_mix) {
                mixer.push_packet(HostId::from_u128(1), packet(&event), at(event.us));
            }
            mix_started = at(next_mix.min(mix_deadline));
            {
                let fifo = ring.lock().unwrap();
                recover = mixer.limit_output_buffer(
                    fifo.buffered_pairs(),
                    fifo.request_pairs,
                    at(next_mix),
                );
            }
            let begin = Instant::now();
            let stats = mixer.mix_frame(&mut pcm, at(next_mix));
            let mix_us = begin.elapsed().as_secs_f64() * 1e6;
            mix_times.push(mix_us.round() as u64);
            let tick = (mix_deadline / rx_period) as usize;
            let stall = match playout {
                Playout::Mixer if tick % (60_000 / FRAME_MS) == 30_000 / FRAME_MS => 32_000.0,
                Playout::ShortMixer if tick % (5000 / FRAME_MS) == 3000 / FRAME_MS => 13_000.0,
                Playout::RandomMixer => random_pause(mix_deadline, rx_period),
                Playout::MixerOnce if tick == 30_000 / FRAME_MS => 32_000.0,
                Playout::RandomMixerOnce if mix_deadline < 60e6 => {
                    random_pause(mix_deadline, rx_period)
                }
                _ => 0.0,
            };
            if stall > 0.0 {
                unresolved += usize::from(pending_recovery.replace(next_mix + stall).is_some());
            }
            let cost = if paired {
                trace[tick % trace.len()].mix_us
            } else {
                mix_us
            };
            let ready = next_mix + cost + stall;
            if let Some((_, s)) = stats.per_source.first() {
                if next_mix >= next_wake {
                    // Count the current mixed block as well as the two software queues.
                    let depth = s.buffered_pairs
                        + ring.lock().unwrap().buffered_pairs()
                        + crate::FRAME_SAMPLES;
                    if s.decoded_frames > last_decoded && depth <= crate::BUFFER_TARGET {
                        wake_recoveries.push((next_mix - next_wake).round() as u64);
                        next_wake += wake_period;
                    } else if next_mix >= next_wake + 500_000.0 {
                        wakes_over_budget += 1;
                        next_wake += wake_period;
                    }
                }
                last_decoded = s.decoded_frames;
                let minute = ((next_mix / 60e6) as usize).min(9);
                minute_depths[minute].0.push(s.buffered_pairs as u64);
                minute_depths[minute]
                    .1
                    .push((ring.lock().unwrap().pcm.len() / 2) as u64);
                priming_recoveries = s.priming_recoveries;
                (plc, fec, dropped) = (s.plc_frames, s.fec_frames, s.dropped_packets);
            }
            if stats.active_sources > 0 {
                if first_write.is_none() {
                    println!(
                        "  startup prefill: {} packets",
                        stats.per_source[0].1.prefill_frames
                    );
                }
                write_at = ready;
                if pcm.iter().any(|v| v.abs() > 0.15) {
                    let seq = (next_mix / tx_period) as usize / CLICK_EVERY * CLICK_EVERY;
                    let residence_ms = stats.per_source[0].1.residence_ms;
                    mixed_click = Some((
                        seq / CLICK_EVERY,
                        Click {
                            mix_us: next_mix,
                            ready_us: ready,
                            estimate_us: encode_at(seq) - seq as f64 * tx_period
                                + 6500.0
                                + trace[seq].encode_us
                                + trace[seq].net_us
                                + residence_ms * 1000.0
                                + ready
                                - next_mix,
                        },
                    ));
                }
            }
            mix_deadline += rx_period;
            next_mix = mix_deadline;
        } else {
            let frames = if playout == Playout::FieldMac {
                960
            } else if matches!(playout, Playout::Request512 | Playout::Request512At44) {
                512
            } else if playout == Playout::Request441At44 {
                441
            } else if out_rate == 44_100 {
                220 + callbacks % 2
            } else {
                480
            };
            let dac_ppm = match playout {
                Playout::PartialDevice => -200.0,
                Playout::FastDevice => 200.0,
                _ => receiver_ppm,
            };
            let sample_us = 1e6 / f64::from(out_rate) / (1.0 + dac_ppm / 1e6);
            let period = frames as f64 * sample_us;
            callbacks += 1;
            if link == Link::Scan
                && next_callback >= 75_350_000.
                && (next_callback - 75_350_000.).rem_euclid(60e6) < period
                || link == Link::ScanOnce
                    && (75_350_000.0..75_350_000.0 + period).contains(&next_callback)
            {
                next_callback += 4.0 * period;
                missed_device += 4;
                continue;
            }
            if matches!(
                playout,
                Playout::RandomDevice | Playout::FieldMac | Playout::FieldWindows
            ) {
                let pause = random_pause(next_callback, period);
                if pause > 0.0 {
                    let missed = (pause / period).ceil();
                    missed_device += missed as usize;
                    unresolved +=
                        usize::from(pending_recovery.replace(next_callback + pause).is_some());
                    next_callback += missed * period;
                    continue;
                }
            }
            let begin = Instant::now();
            if active {
                depths.push((ring.lock().unwrap().pcm.len() / 2) as u64);
            }
            let read = pull(
                frames,
                &mut output,
                Some(at(next_callback + 2.0 * period)),
                at(next_callback),
            );
            callback_times.push(begin.elapsed().as_micros() as u64);
            if active && read < frames {
                underruns += 1;
                first_short.get_or_insert(next_callback);
            }
            // At nominal clocks the unstalled callback consumes exactly one mixer frame.
            // Require a full callback and at most one reserve frame to mark the first recovery.
            if let Some(end) = pending_recovery {
                if next_callback >= end
                    && read == frames
                    && ring.lock().unwrap().pcm.len() <= FRAME_FLOATS
                {
                    recovery_us.push((next_callback - end).round() as u64);
                    pending_recovery = None;
                }
            }
            if let Some(index) = output.iter().step_by(2).position(|s| s.abs() > 0.15) {
                let seq = (next_callback / tx_period) as usize / CLICK_EVERY * CLICK_EVERY;
                let Some(Click {
                    mix_us,
                    ready_us,
                    estimate_us,
                }) = clicks[seq / CLICK_EVERY]
                else {
                    panic!("detected an onset without a matching mixed click at {next_callback}");
                };
                let start = next_callback + period;
                let gap = start + index as f64 * sample_us - last_above;
                let last = output
                    .iter()
                    .step_by(2)
                    .rposition(|s| s.abs() > 0.15)
                    .unwrap();
                last_above = start + last as f64 * sample_us;
                if std::mem::replace(&mut detected[seq / CLICK_EVERY], true) {
                    separated += usize::from(gap > FRAME_US);
                    echoes += 1;
                    next_callback += period;
                    continue;
                }
                let frame = &trace[seq];
                let origin = seq as f64 * tx_period;
                // Model one period of endpoint lead and the offset of the actual PCM onset.
                let offset = index as f64 * sample_us;
                let played = next_callback + period + offset;
                let total = played - origin;
                if estimate_us.is_finite() {
                    estimate_errors.push((total - estimate_us).abs().round() as u64);
                }
                assert!((0.0..490_000.0).contains(&total), "ambiguous click");
                click_delay[seq / CLICK_EVERY] = Some(total);
                minute_clicks[((origin / 60e6) as usize).min(9)].push(total.round() as u64);
                for (stage, (samples, us)) in stages
                    .iter_mut()
                    .zip([
                        encode_at(seq) - origin,
                        frame.encode_us,
                        arrival(seq) - encode_at(seq) - frame.encode_us,
                        mix_us - arrival(seq),
                        ready_us - mix_us,
                        offset,
                        next_callback + period - ready_us,
                        total,
                    ])
                    .enumerate()
                {
                    // A concealed onset can be audible even if its original packet never
                    // arrived in time. Only delivered packets have a network and jitter wait.
                    if !us.is_finite() || matches!(stage, 2 | 3) && arrival(seq) > mix_us {
                        continue;
                    }
                    samples.push(us.round() as u64);
                }
                if origin < 60e6 {
                    first_minute.push(total.round() as u64);
                } else if origin < 120e6 {
                    second_minute.push(total.round() as u64);
                }
                if origin >= end - 60e6 {
                    last_minute.push(total.round() as u64);
                }
            }
            next_callback += period;
        }
    }
    unresolved += usize::from(pending_recovery.is_some());
    println!("  skipped device periods={missed_device}, recovered={}, unresolved={unresolved}, worst recovery={:.1} ms",
        recovery_us.len(), recovery_us.iter().copied().max().unwrap_or_default() as f64 / 1000.0);
    println!(
        "  DAC minute medians (ms): {:?}",
        minute_clicks.each_ref().map(|v| summary(v).p50_us / 1000.0)
    );
    println!(
        "  expired mix blocks / FIFO pairs: {} / {}",
        mixer
            .source_stats(at(end))
            .first()
            .map_or(0, |s| s.1.expired_blocks),
        ring.lock().unwrap().expired_pairs
    );
    if field.is_some() {
        assert!(minute_clicks.iter().all(|v| summary(v).p50_us < 150_000.));
        assert!(stages[7].iter().all(|&d| d <= 235_000), "stale DAC onset");
    }
    if link == Link::Scan {
        let floor = summary(&first_minute).p50_us;
        let mut recovery = Vec::new();
        for second in (75..590).step_by(60) {
            let after = second as f64 * 1e6 + 350_000. + 4.0 * rx_period;
            let first = (after / (CLICK_EVERY as f64 * tx_period)).ceil() as usize;
            let hits = click_delay[first..]
                .windows(2)
                .position(|p| p.iter().all(|t| t.is_some_and(|v| v <= floor + FRAME_US)));
            recovery.push(
                hits.map(|n| ((n + first) as f64 * CLICK_EVERY as f64 * tx_period - after) / 1e6),
            );
        }
        assert!(
            recovery.iter().all(|hit| hit.is_some_and(|s| s <= 2.0)),
            "scan did not recover: {recovery:?}"
        );
        println!("  isolated scan floor {floor} us, consecutive clicks back within 10 ms (s): {recovery:?}");
    }
    // These limits are measured on the saved timing fixture and stock codec.
    if paired
        && std::env::var_os("SEAM_AUDIO_BENCH_BITRATE").is_none()
        && std::env::var_os("SEAM_AUDIO_BENCH_LOSS_HINT").is_none()
    {
        let limits = match (link, playout) {
            (Link::Scan, _) => Some((19, 540, 0, 1200)),
            (_, Playout::FieldWindows) => Some((23, 37_680, 1, 1158)),
            (_, Playout::FieldMac) => Some((74, 28_260, 1, 1166)),
            _ => None,
        };
        if let Some((shorts, conceal_ms, repeats, onsets)) = limits {
            let concealed = (plc + crate::codec::FEC_WITHOUT_COPY.get()) * FRAME_MS as u64;
            assert!(underruns <= shorts && concealed <= conceal_ms && separated <= repeats,
                "continuity regression: {underruns} short, {concealed} ms concealed, {separated} repeats");
            assert!(stages[7].len() >= onsets, "too few detected onsets");
        }
    }
    let count = stages[7].len();
    if matches!(link, Link::W2(_)) {
        println!("  radio wakes back to 40 ms of software PCM within 500 ms: {}, missed={}, worst successful={:.1} ms",
            wake_recoveries.len(), wakes_over_budget, summary(&wake_recoveries).max_us / 1000.0);
    }
    let bytes = extra_bytes
        + field.as_ref().map_or_else(
            || trace.iter().map(|f| f.packet.payload.len()).sum::<usize>(),
            |f| f.bytes,
        );
    println!(
        "  concealed={} ms (including {} FEC calls without LBRR), sent Opus payload={:.2} kbit/s",
        (plc + crate::codec::FEC_WITHOUT_COPY.get()) * FRAME_MS as u64,
        crate::codec::FEC_WITHOUT_COPY.get(),
        bytes as f64 * 8.0 / (trace.len() * FRAME_MS) as f64
    );
    println!("  repeat detections separated by more than one frame: {separated}");
    println!(
        "  total >40 / >80 ms: {} / {}; minute 10 minus minute 2: {:.2} ms",
        stages[7].iter().filter(|&&us| us > 40_000).count(),
        stages[7].iter().filter(|&&us| us > 80_000).count(),
        (summary(&last_minute).p50_us - summary(&second_minute).p50_us) / 1000.0
    );
    print!("  minute medians, jitter+decoded tail / FIFO before write (ms):");
    for (jitter, fifo) in &minute_depths {
        print!(
            " {:.2}/{:.2}",
            summary(jitter).p50_us / 48.0,
            summary(fifo).p50_us / 48.0
        );
    }
    println!();
    let callback = summary(&callback_times);
    let error = summary(&estimate_errors);
    println!(
        "  end-to-end estimate absolute error p50/p99/max (us): {} / {} / {}",
        error.p50_us, error.p99_us, error.max_us
    );
    let depth = summary(&depths);
    println!("  first mix write / first short (us): {first_write:?} / {first_short:?}; FIFO at DAC p50/p99/max (48 kHz pairs): {} / {} / {}", depth.p50_us, depth.p99_us, depth.max_us);
    println!(
        "  observed output callback PCM read p50/p99/max: {} / {} / {} us",
        callback.p50_us, callback.p99_us, callback.max_us
    );
    let observed = summary(&mix_times);
    println!(
        "  observed decode/mix: {} / {} / {} us",
        observed.p50_us, observed.p99_us, observed.max_us
    );
    assert!(
        count > RUN_FRAMES / CLICK_EVERY * 9 / 10,
        "click detector lost lock"
    );
    println!("{name} ({count}/{} clicks, {echoes} repeat detections) PLC={plc} FEC={fec} drops={dropped} priming_recoveries={priming_recoveries} underruns={underruns} drift={:.2} ms",
        RUN_FRAMES / CLICK_EVERY, (summary(&last_minute).p50_us - summary(&first_minute).p50_us) / 1000.0);
    for (label, samples) in [
        "capture",
        "encode",
        "net",
        "jitter wait",
        "decode/mix",
        "sample offset",
        "ring/device",
        "total",
    ]
    .iter()
    .zip(&stages)
    {
        let s = summary(samples);
        println!(
            "  {label:18} {:7.3} / {:7.3} / {:7.3} ms",
            s.p50_us / 1000.0,
            s.p99_us / 1000.0,
            s.max_us / 1000.0
        );
    }
}

#[cfg(not(target_os = "linux"))]
#[test]
fn output_buffer_request_is_one_mixer_period_when_the_device_allows_it() {
    let range = cpal::SupportedBufferSize::Range { min: 15, max: 4096 };
    assert_eq!(mixer_period_frames(48_000, &range), Some(480));
    assert_eq!(mixer_period_frames(44_100, &range), Some(441));
    assert_eq!(mixer_period_frames(96_000, &range), Some(960));
    // No whole number of frames is 10 ms, or the device cannot deliver it.
    assert_eq!(mixer_period_frames(22_050, &range), None);
    let narrow = cpal::SupportedBufferSize::Range {
        min: 512,
        max: 4096,
    };
    assert_eq!(mixer_period_frames(48_000, &narrow), None);
    assert_eq!(
        mixer_period_frames(48_000, &cpal::SupportedBufferSize::Unknown),
        None
    );
}

#[test]
fn expired_audio_never_reaches_a_restarted_or_late_dac() {
    let epoch = Instant::now();
    for rate in [48_000, 44_100] {
        let ring = Arc::new(Mutex::new(PlaybackRing::new()));
        let mut pull = timed_output_reader(Arc::clone(&ring), rate);
        let mut output = Vec::new();
        for minute in 0..10 {
            let now = epoch + Duration::from_secs(60 * minute);
            let deadline = now + Duration::from_millis(150);
            ring.lock()
                .unwrap()
                .push_before(&[0.75; FRAME_FLOATS], now, deadline);
            // A short device request can leave PCM inside the rate converter.
            assert_eq!(pull(64, &mut output, None, now), 64);
            let resumed = deadline + Duration::from_millis(1);
            assert_eq!(pull(480, &mut output, None, resumed), 0);
            assert!(output.iter().all(|&v| v == 0.0));
            ring.lock().unwrap().push_before(
                &[0.1; FRAME_FLOATS],
                resumed,
                resumed + Duration::from_millis(150),
            );
            assert_eq!(pull(64, &mut output, None, resumed), 64);
            assert!(output.iter().all(|v| v.abs() < 0.2));
        }
    }
}

#[test]
fn sustained_deadline_converter_keeps_fresh_tail_after_partial_request() {
    let epoch = Instant::now();
    let ring = Arc::new(Mutex::new(PlaybackRing::new()));
    let mut pull = timed_output_reader(Arc::clone(&ring), 44_100);
    {
        let mut fifo = ring.lock().unwrap();
        // A previous partial read or splice left two spans in one converter input.
        fifo.pcm.extend([0.5; 200]);
        fifo.deadlines.push(200, epoch + Duration::from_millis(15));
        fifo.pcm.extend([0.2; FRAME_FLOATS - 200]);
        fifo.deadlines
            .push(FRAME_FLOATS - 200, epoch + Duration::from_millis(150));
    }
    let mut output = Vec::new();
    assert_eq!(pull(128, &mut output, None, epoch), 128);
    assert_eq!(
        pull(128, &mut output, None, epoch + Duration::from_millis(20)),
        128
    );
    assert!(output.iter().all(|&s| (s - 0.2).abs() < 0.001));
}

#[test]
fn driver_queue_growth_counts_against_the_same_capture_deadline() {
    let epoch = Instant::now();
    let ring = Arc::new(Mutex::new(PlaybackRing::new()));
    let mut pull = timed_output_reader(Arc::clone(&ring), SAMPLE_RATE);
    let mut output = Vec::new();
    let ms = |n| epoch + Duration::from_millis(n);
    ring.lock()
        .unwrap()
        .push_before(&[0.1; FRAME_FLOATS], epoch, ms(200));
    assert_eq!(pull(480, &mut output, Some(ms(60)), epoch), 480);
    ring.lock()
        .unwrap()
        .push_before(&[0.1; FRAME_FLOATS], ms(10), ms(210));
    // Same device, callbacks still punctual. Its predicted playback moved 250 ms out.
    assert_eq!(pull(480, &mut output, Some(ms(270)), ms(10)), 0);
    assert!(output.iter().all(|&v| v == 0.0));
    for at in (20..2000).step_by(10) {
        ring.lock()
            .unwrap()
            .push_before(&[0.1; FRAME_FLOATS], ms(at), ms(at + 200));
        let count = pull(480, &mut output, Some(ms(at + 260)), ms(at));
        if at >= 1010 {
            assert_eq!(count, 480, "sustained device lead at {at}");
        }
    }
    for (at, tail, expected) in [(2000, 2060, 480), (2010, 2270, 0)] {
        ring.lock()
            .unwrap()
            .push_before(&[0.1; FRAME_FLOATS], ms(at), ms(at + 200));
        assert_eq!(pull(480, &mut output, Some(ms(tail)), ms(at)), expected);
    }
}

#[test]
fn sustained_combined_backlog_splices_back_to_target() {
    let epoch = Instant::now();
    let id = HostId::from_u128(1);
    let mut encoder = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
    let tone = [0.1; FRAME_FLOATS];
    let mut wire = [0; MAX_OPUS_PACKET_BYTES];
    let bytes = encoder.encode_frame(&tone, &mut wire).unwrap();
    let packet = |seq| AudioPacket {
        flags: FLAG_FEC_ENABLED,
        stream_id: 1,
        seq,
        timestamp_ms: seq * FRAME_MS as u32,
        payload: wire[..bytes].to_vec(),
    };
    // Exercise excess held by the source, the device, and both below 70 ms individually.
    for (source_frames, fifo_frames) in [(8, 0), (2, 6), (4, 4)] {
        let mut mixer = AudioMixer::new();
        for seq in 0..source_frames {
            mixer.push_packet(
                id,
                packet(seq),
                epoch + Duration::from_millis(u64::from(seq) * FRAME_MS as u64),
            );
        }
        let epoch = epoch + Duration::from_millis(u64::from(source_frames - 1) * FRAME_MS as u64);
        let ring = Arc::new(Mutex::new(PlaybackRing::new()));
        let mut pull = timed_output_reader(Arc::clone(&ring), SAMPLE_RATE);
        let mut output = Vec::new();
        {
            let mut fifo = ring.lock().unwrap();
            for _ in 0..fifo_frames {
                fifo.push(&tone, epoch);
            }
            // A prior mixer pause would normally protect all this PCM from shortening.
            fifo.reserve_periods = 8;
        }
        let mut pcm = [0.0; FRAME_FLOATS];
        let mut depth = 0;
        for tick in 0..200 {
            let now = epoch + Duration::from_millis(u64::from(tick) * FRAME_MS as u64);
            if tick > 0 {
                mixer.push_packet(id, packet(source_frames + tick - 1), now);
            }
            let buffered = ring.lock().unwrap().buffered_pairs();
            let source = mixer.source_stats(now)[0].1;
            depth = source.buffered_pairs + buffered;
            if tick < 100 {
                assert_eq!(depth, 8 * crate::FRAME_SAMPLES);
            }
            if tick == 102 {
                assert!(depth <= crate::BUFFER_TARGET);
            }
            let recover = mixer.limit_buffer(buffered, now);
            assert_eq!(mixer.mix_into(&mut pcm, now), 1);
            ring.lock().unwrap().push_mixed(
                &pcm,
                0,
                recover,
                now,
                now,
                now + Duration::from_millis(150),
            );
            assert_eq!(
                pull(crate::FRAME_SAMPLES, &mut output, None, now),
                crate::FRAME_SAMPLES
            );
        }
        assert!(
            depth <= crate::BUFFER_TARGET,
            "{source_frames}/{fifo_frames}: {depth}"
        );
        let stats = mixer.source_stats(epoch)[0].1;
        assert_eq!((stats.plc_frames, stats.dropped_packets), (0, 0));
    }
}

#[test]
fn output_recovery_keeps_stereo_in_phase_and_respects_mixer_stalls() {
    let epoch = Instant::now();
    let mut tone = [0.0; FRAME_FLOATS];
    for (i, pair) in tone.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let sample = (std::f32::consts::TAU * (i % 120) as f32 / 120.0).sin();
        *pair = [sample, -sample * 0.5];
    }
    for (writes_ms, removed) in [([0, 10, 20, 30], 120), ([0, 42, 43, 44], 0)] {
        let ring = Arc::new(Mutex::new(PlaybackRing::new()));
        for ms in writes_ms {
            ring.lock()
                .unwrap()
                .push(&tone, epoch + Duration::from_millis(ms));
        }
        let mut read = output_reader(Arc::clone(&ring), SAMPLE_RATE);
        let mut out = Vec::new();
        assert_eq!(read(FRAME_FLOATS / 2, &mut out), FRAME_FLOATS / 2);
        assert_eq!(
            ring.lock().unwrap().pcm.len(),
            3 * FRAME_FLOATS - 2 * removed
        );
        assert!(tone.iter().zip(out).all(|(a, b)| (a - b).abs() < 1e-6));
    }
}

#[test]
fn borrowed_pcm_returns_on_a_missed_write_including_partial_device_requests() {
    let now = Instant::now();
    let mut tone = [0.0; FRAME_FLOATS];
    for (i, pair) in tone.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let s = (std::f32::consts::TAU * (i % 120) as f32 / 120.0).sin();
        *pair = [s, -0.5 * s];
    }
    for partial in [false, true] {
        let ring = Arc::new(Mutex::new(PlaybackRing::new()));
        let mut fifo = ring.lock().unwrap();
        fifo.lookahead_pairs = crate::PLAYBACK_ADVANCE;
        fifo.push(&tone, now);
        fifo.push(&tone, now + Duration::from_millis(10));
        drop(fifo);
        let mut read = output_reader(Arc::clone(&ring), SAMPLE_RATE);
        let mut out = Vec::new();
        assert_eq!(read(480, &mut out), 480);
        assert_eq!(ring.lock().unwrap().advance, 120);
        assert_eq!(ring.lock().unwrap().pcm.len(), FRAME_FLOATS);
        if partial {
            for n in [360, 1, 9, 110] {
                assert_eq!(read(n, &mut out), n);
                assert!(out
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .all(|s| (s[0] * 0.5 + s[1]).abs() < 1e-6));
            }
        } else {
            assert_eq!(read(480, &mut out), 480);
            assert!(tone.iter().zip(&out).all(|(a, b)| (a - b).abs() < 1e-5));
        }
        assert_eq!(ring.lock().unwrap().advance, 0);
        assert_eq!(read(480, &mut out), 0);
    }
}

#[test]
fn skew_reserve_keeps_unheard_pcm_for_two_late_writes() {
    let now = Instant::now();
    let ring = Arc::new(Mutex::new(PlaybackRing::new()));
    let mut read = output_reader(Arc::clone(&ring), SAMPLE_RATE);
    let mut out = Vec::new();
    let mut frame = [0.0; FRAME_FLOATS];
    let mut last = 0.0;
    for tick in 0..20 {
        for (i, pair) in frame.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let sample = (tick * crate::FRAME_SAMPLES + i + 1) as f32 / 10_000.0;
            *pair = [sample, -sample];
        }
        let mut fifo = ring.lock().unwrap();
        fifo.reserve_periods = 2;
        fifo.lookahead_pairs = 4 * crate::FRAME_SAMPLES / 3;
        fifo.push(&frame, now + Duration::from_millis(tick as u64 * 10));
        drop(fifo);
        if tick >= 2 {
            assert_eq!(read(480, &mut out), 480);
            last = out[out.len() - 2];
        }
    }

    assert_eq!(ring.lock().unwrap().advance, 640);
    // The device changes request size while the mixer misses both writes.
    for frames in [480, 120, 1, 9, 350] {
        assert_eq!(read(frames, &mut out), frames);
        assert!(out
            .as_chunks::<2>()
            .0
            .iter()
            .all(|&[l, r]| l >= last && r == -l));
        last = out[out.len() - 2];
    }
    assert_eq!(ring.lock().unwrap().advance, 0);
    assert_eq!(read(480, &mut out), 0);
}

#[cfg(windows)]
fn shared_periods() -> windows::core::Result<(u32, [u32; 4])> {
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient3, IMMDeviceEnumerator, MMDeviceEnumerator,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    // A dedicated COM apartment. Query the mix format without initializing a stream.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let result = (|| {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let device = devices.GetDefaultAudioEndpoint(eRender, eConsole)?;
            let client: IAudioClient3 = device.Activate(CLSCTX_ALL, None)?;
            let format = client.GetMixFormat()?;
            let rate = (*format).nSamplesPerSec;
            let [mut default, mut step, mut min, mut max] = [0; 4];
            let periods = client.GetSharedModeEnginePeriod(
                format,
                &mut default,
                &mut step,
                &mut min,
                &mut max,
            );
            CoTaskMemFree(Some(format.cast()));
            periods.map(|()| (rate, [default, step, min, max]))
        })();
        CoUninitialize();
        result
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "ten simulated minutes per scenario; use release mode"]
async fn glass_to_glass() {
    #[cfg(not(target_os = "linux"))]
    if let Some(dev) = cpal::default_host().default_output_device() {
        println!(
            "default output config (query only): {:?}",
            dev.default_output_config()
        );
    }
    #[cfg(windows)]
    println!(
        "IAudioClient3 rate, default/step/min/max frames (query only): {:?}",
        std::thread::spawn(shared_periods).join().unwrap()
    );
    let mut trace = capture_trace(None).await;
    paired_timings(&mut trace);
    run(&trace, "clean", 0.0, 0.0, Link::Clean, Playout::None);
    run(&trace, "isolated scan", 0.0, 0.0, Link::Scan, Playout::None);
    for (name, mode, skew) in [
        ("field Windows to Mac", Playout::FieldWindows, 200.0),
        ("field Mac to Windows", Playout::FieldMac, -200.0),
    ] {
        run(&trace, name, skew, -skew, W2, mode);
    }
    for (name, link) in [("W1", Link::W1), ("W2", W2), ("W3", Link::W3)] {
        run(&trace, name, 0.0, 0.0, link, Playout::None);
        if std::env::var_os("SEAM_AUDIO_BENCH_WEAK_SKEW").is_some() {
            for (clock, ppm) in [("fast", 200.0), ("slow", -200.0)] {
                run(
                    &trace,
                    &format!("{name} {clock}"),
                    ppm,
                    -ppm,
                    link,
                    Playout::None,
                );
            }
        }
    }
    if std::env::var_os("SEAM_AUDIO_BENCH_WEAK_SKEW").is_some() {
        for schedule in [
            WakeSchedule {
                seed: 0x71ab,
                first_ms: 4321,
                period_ms: 8173,
            },
            WakeSchedule {
                seed: 0xd5e9,
                first_ms: 2017,
                period_ms: 13411,
            },
        ] {
            run(
                &trace,
                &format!("W2 holdout {:04x}", schedule.seed),
                200.0,
                -200.0,
                Link::W2(schedule),
                Playout::None,
            );
        }
    }
    for ppm in [-500, -200, 200, 500] {
        run(
            &trace,
            &format!("source {ppm:+} ppm"),
            f64::from(ppm),
            0.0,
            Link::Clean,
            Playout::None,
        );
    }
    run(
        &trace,
        "fast source",
        200.0,
        -200.0,
        Link::Clean,
        Playout::None,
    );
    run(
        &trace,
        "slow source",
        -200.0,
        200.0,
        Link::Clean,
        Playout::None,
    );
    run(
        &trace,
        "jitter/loss",
        0.0,
        0.0,
        Link::JitterLoss,
        Playout::None,
    );
    run(
        &trace,
        "fast source + jitter/loss",
        200.0,
        -200.0,
        Link::JitterLoss,
        Playout::None,
    );
    run(
        &trace,
        "slow source + jitter/loss",
        -200.0,
        200.0,
        Link::JitterLoss,
        Playout::None,
    );
    run(
        &trace,
        "mixer stalls",
        0.0,
        0.0,
        Link::Clean,
        Playout::Mixer,
    );
    run(
        &trace,
        "13 ms mixer stalls",
        0.0,
        0.0,
        Link::Clean,
        Playout::ShortMixer,
    );
    run(
        &trace,
        "random mixer stalls",
        0.0,
        0.0,
        Link::Clean,
        Playout::RandomMixer,
    );
    run(
        &trace,
        "random device stalls",
        0.0,
        0.0,
        Link::Clean,
        Playout::RandomDevice,
    );
    run(
        &trace,
        "44.1 kHz partial, fast DAC",
        0.0,
        0.0,
        Link::Clean,
        Playout::FastDevice,
    );
    run(
        &trace,
        "44.1 kHz partial, slow DAC",
        0.0,
        0.0,
        Link::Clean,
        Playout::PartialDevice,
    );
    // One disturbance, then a steady link: what stays behind, and for how long.
    for (name, link, playout) in [
        ("once: 32 ms mixer stall", Link::Clean, Playout::MixerOnce),
        (
            "once: random mixer stalls in minute 1",
            Link::Clean,
            Playout::RandomMixerOnce,
        ),
        ("once: scan", Link::ScanOnce, Playout::None),
        ("once: W2 in minute 1", Link::W2Once, Playout::None),
    ] {
        run(&trace, name, 0.0, 0.0, link, playout);
    }
    // The Mac asks for 512 pairs per callback, not the 480 the mixer writes.
    for (name, link) in [
        ("512: clean", Link::Clean),
        ("512: W1", Link::W1),
        ("512: owner link", Link::Owner(false)),
        ("512: owner link, busy hour", Link::Owner(true)),
    ] {
        run(&trace, name, 0.0, 0.0, link, Playout::Request512);
        for (rate, playout) in [
            ("44.1 kHz 512", Playout::Request512At44),
            ("44.1 kHz 441", Playout::Request441At44),
        ] {
            let name = name.trim_start_matches("512: ");
            run(&trace, &format!("{rate}: {name}"), 0.0, 0.0, link, playout);
        }
    }
    for (name, link) in [
        ("owner link", Link::Owner(false)),
        ("owner link, busy hour", Link::Owner(true)),
    ] {
        run(&trace, name, 0.0, 0.0, link, Playout::None);
        run(
            &trace,
            &format!("{name}, fast"),
            200.0,
            -200.0,
            link,
            Playout::None,
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "paired radio contention at the mock DAC; use release mode"]
async fn contended_airtime() {
    for &rate in &[112_000, 64_000, 64_000, 112_000, 112_000, 64_000] {
        let mut trace = capture_trace(Some(rate)).await;
        paired_timings(&mut trace);
        let mut radio = quality::Radio::default();
        for (seq, frame) in trace.iter_mut().enumerate() {
            radio.bitrate(seq, 0, rate);
            frame.net_us += radio.send(seq, frame.packet.payload.len());
        }
        run(
            &trace,
            &format!("W3 airtime {rate}"),
            0.0,
            0.0,
            Link::W3,
            Playout::None,
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "paired W3 delayed-copy admission at the mock DAC; use release mode"]
async fn delayed_copy_at_dac() {
    let mut trace = capture_trace(None).await;
    paired_timings(&mut trace);
    for order in [
        [None, Some(2), Some(3)],
        [Some(3), Some(2), None],
        [None, Some(2), Some(3)],
    ] {
        for lag in order {
            let name = format!("W3 repair {lag:?}");
            run_with_copy(&trace, &name, 0.0, 0.0, Link::W3, Playout::None, lag);
        }
    }
}

#[test]
fn recurring_transit_step_and_burst_stalls_recover_to_continuous_playback() {
    let pkts = stall_packets();
    for (name, max_post_recovery_gaps, sched) in stall_scenarios().iter().take(3) {
        let r = stall_run(&pkts, sched);
        assert_eq!(
            r.healthy_silent_cbs, 0,
            "{name}: healthy period had silence"
        );
        assert_eq!(r.gaps_at_2s, 0, "{name}: healthy period had gap_frames");
        assert_eq!(
            r.fault_silent_cbs, 0,
            "{name}: audible silence persisted past 2 s of fault onset"
        );
        assert!(
            r.gaps_4_to_10s <= *max_post_recovery_gaps,
            "{name}: gap_frames kept growing after 2 s recovery ({} > {max_post_recovery_gaps})",
            r.gaps_4_to_10s
        );
        assert_eq!(
            r.post_recovery_silent_cbs, 0,
            "{name}: silence after returning to healthy link"
        );
        assert_eq!(r.expired_blocks, 0, "{name}: unexpected expired blocks");
        assert_eq!(r.expired_pairs, 0, "{name}: unexpected expired FIFO pairs");
        assert!(
            r.final_depth_pairs <= 6 * crate::FRAME_SAMPLES,
            "{name}: software buffer did not drain back after fault ended ({} ms)",
            r.final_depth_pairs as f64 / 48.0
        );
    }
}

/// Paired measurement for the recurring-stall reserve: gaps against added software depth.
/// Simulated only (virtual clock, in-memory DAC). Run with `--nocapture` to print the table.
#[test]
fn recurring_stall_reserve_depth_and_drain() {
    let pkts = stall_packets();
    println!(
        "scenario\tsilent_cbs_2_10s\tsilent_cbs_total\tgaps_2_10s\tgaps_4_10s\tgaps_total\tdepth_mean_ms\tdepth_p95_ms\tdepth_max_ms\tdrain_ms\thealthy_ms\tfinal_ms"
    );
    for (name, _, sched) in &stall_scenarios() {
        let r = stall_run(&pkts, sched);
        let ms = |pairs: f64| pairs / 48.0;
        let fault: Vec<usize> = r
            .depth
            .iter()
            .filter(|(us, _)| (4_000_000.0..10_000_000.0).contains(us))
            .map(|&(_, d)| d)
            .collect();
        let healthy: Vec<usize> = r
            .depth
            .iter()
            .filter(|(us, _)| (1_000_000.0..2_000_000.0).contains(us))
            .map(|&(_, d)| d)
            .collect();
        let mean = |v: &[usize]| v.iter().sum::<usize>() as f64 / v.len() as f64;
        let mut sorted = fault.clone();
        sorted.sort_unstable();
        let p95 = sorted[sorted.len() * 95 / 100];
        // Drained: the last callback after the fault still above the normal 40 ms target.
        let limit = (crate::BUFFER_TARGET + 96) as f64;
        let last: Vec<usize> = r.depth[r.depth.len() - 100..].iter().map(|x| x.1).collect();
        let drain = r
            .depth
            .iter()
            .rev()
            .find(|&&(us, d)| us >= 10_000_000.0 && d as f64 > limit)
            .map_or(0.0, |&(us, _)| (us - 10_000_000.0) / 1000.0 + 10.0);
        println!(
            "{name}\t{}\t{}\t{}\t{}\t{}\t{:.1}\t{:.1}\t{:.1}\t{drain:.0}\t{:.1}\t{:.1}",
            r.silent_2_to_10s,
            r.silent_total,
            r.gaps_at_10s - r.gaps_at_2s,
            r.gaps_4_to_10s,
            r.gaps_total,
            ms(mean(&fault)),
            ms(p95 as f64),
            ms(*sorted.last().unwrap() as f64),
            ms(mean(&healthy)),
            ms(mean(&last)),
        );
        assert!(
            mean(&last) <= limit,
            "{name}: the reserve was not handed back after the fault ({:.1} ms)",
            ms(mean(&last))
        );
        if name.starts_with("90ms_bursts_then_50ms") {
            // Four seconds after the long stalls stopped the reserve fits the short ones.
            let late = r
                .depth
                .iter()
                .filter(|x| (9_000_000.0..10_000_000.0).contains(&x.0));
            let peak = late.map(|x| x.1).max().unwrap();
            assert!(
                peak <= 7 * crate::FRAME_SAMPLES,
                "{name}: reserve still sized for the old stalls ({:.1} ms)",
                ms(peak as f64)
            );
        }
        assert_eq!(
            r.healthy_silent_cbs, 0,
            "{name}: healthy period had silence"
        );
        assert_eq!(r.expired_blocks, 0, "{name}: unexpected expired blocks");
        assert_eq!(r.expired_pairs, 0, "{name}: unexpected expired FIFO pairs");
        assert_eq!(
            r.post_recovery_silent_cbs, 0,
            "{name}: silence after returning to healthy link"
        );
    }
}

type StallSchedule = Box<dyn Fn(usize) -> f64>;

struct StallRun {
    healthy_silent_cbs: usize,
    fault_silent_cbs: usize,
    post_recovery_silent_cbs: usize,
    silent_2_to_10s: usize,
    silent_total: usize,
    gaps_at_2s: u64,
    gaps_at_10s: u64,
    gaps_4_to_10s: u64,
    gaps_total: u64,
    expired_blocks: u64,
    expired_pairs: u64,
    final_depth_pairs: usize,
    /// `(callback time in us, source queue + decoded tail + device FIFO in stereo pairs)`.
    depth: Vec<(f64, usize)>,
}

/// 18 s of a 440 Hz tone: 0..2 s healthy, 2..10 s fault, 10..18 s healthy.
fn stall_packets() -> Vec<AudioPacket> {
    let mut enc = AudioEncoder::new(DEFAULT_BITRATE_BPS).unwrap();
    let mut wire = [0u8; MAX_OPUS_PACKET_BYTES];
    let total_frames = 1800usize;
    let mut pkts = Vec::with_capacity(total_frames);
    for seq in 0..total_frames {
        let mut pcm = [0.0f32; FRAME_FLOATS];
        for i in 0..crate::FRAME_SAMPLES {
            let t = (seq * crate::FRAME_SAMPLES + i) as f32 / 48_000.0;
            let s = (std::f32::consts::TAU * 440.0 * t).sin() * 0.4;
            pcm[i * 2] = s;
            pcm[i * 2 + 1] = s;
        }
        let n = enc.encode_frame(&pcm, &mut wire).unwrap();
        pkts.push(AudioPacket {
            flags: FLAG_FEC_ENABLED,
            stream_id: 1,
            seq: seq as u32,
            timestamp_ms: (seq * FRAME_MS) as u32,
            payload: wire[..n].to_vec(),
        });
    }
    pkts
}

/// `(name, allowed gap_frames from 4 to 10 s, arrival time in us by sequence)`. The first
/// three are the field-like faults; the last two probe the cost of the reserve on mild links.
fn stall_scenarios() -> Vec<(&'static str, u64, StallSchedule)> {
    // Packets `first..first + len` are held and released together after the last one.
    fn held(seq: usize, first: usize, len: usize) -> f64 {
        (first + len) as f64 * 10_000.0 + 3_000.0 + (seq - first) as f64 * 200.0
    }
    vec![
        (
            "sustained_85ms_step_with_jitter_dips_to_35ms",
            0,
            Box::new(|seq| {
                let base = (seq + 1) as f64 * 10_000.0;
                let j = f64::from(noise(seq) % 4_000);
                if !(200..1000).contains(&seq) {
                    base + j
                } else {
                    let d = if (seq / 10) % 2 == 0 {
                        85_000.0
                    } else {
                        35_000.0
                    };
                    base + d + j
                }
            }),
        ),
        (
            "periodic_90ms_burst_stalls_every_200ms",
            0,
            Box::new(|seq| {
                let base = (seq + 1) as f64 * 10_000.0;
                let j = f64::from(noise(seq) % 4_000);
                if !(200..1000).contains(&seq) {
                    base + j
                } else {
                    let phase = (seq - 200) % 20;
                    if phase < 9 {
                        held(seq, seq - phase, 9)
                    } else {
                        base + j
                    }
                }
            }),
        ),
        (
            "periodic_102_4ms_wifi_dtim_bursts",
            3,
            Box::new(|seq| {
                let base = (seq + 1) as f64 * 10_000.0;
                let j = f64::from(noise(seq) % 4_000);
                if !(200..1000).contains(&seq) {
                    base + j
                } else {
                    let t = base - 2_000_000.0;
                    let k = (t / 102_400.0).ceil();
                    let wake = 2_000_000.0 + k * 102_400.0;
                    wake + f64::from(noise(seq) % 2_000)
                }
            }),
        ),
        (
            "mild_60ms_hiccup_every_1500ms",
            0,
            Box::new(|seq| {
                let base = (seq + 1) as f64 * 10_000.0;
                let j = f64::from(noise(seq) % 4_000);
                let phase = seq.wrapping_sub(200) % 150;
                if (200..1000).contains(&seq) && phase < 6 {
                    held(seq, seq - phase, 6)
                } else {
                    base + j
                }
            }),
        ),
        (
            "double_90ms_stall_once",
            0,
            Box::new(|seq| {
                let base = (seq + 1) as f64 * 10_000.0;
                let j = f64::from(noise(seq) % 4_000);
                match seq {
                    200..209 => held(seq, 200, 9),
                    250..259 => held(seq, 250, 9),
                    _ => base + j,
                }
            }),
        ),
        (
            "irregular_90ms_stalls_200_to_1200ms_apart",
            0,
            Box::new(|seq| {
                let base = (seq + 1) as f64 * 10_000.0;
                let j = f64::from(noise(seq) % 4_000);
                let mut first = 200;
                let mut k = 0;
                while first + 9 <= 1000 {
                    if (first..first + 9).contains(&seq) {
                        return held(seq, first, 9);
                    }
                    first += 20 + noise(7_000 + k) as usize % 101;
                    k += 1;
                }
                base + j
            }),
        ),
        (
            "90ms_bursts_then_50ms_hiccups_every_500ms",
            0,
            Box::new(|seq| {
                let base = (seq + 1) as f64 * 10_000.0;
                let j = f64::from(noise(seq) % 4_000);
                let phase = seq.wrapping_sub(200) % 20;
                let late = seq.wrapping_sub(500) % 50;
                if (200..500).contains(&seq) && phase < 9 {
                    held(seq, seq - phase, 9)
                } else if (500..1000).contains(&seq) && late < 5 {
                    held(seq, seq - late, 5)
                } else {
                    base + j
                }
            }),
        ),
    ]
}

fn stall_run(pkts: &[AudioPacket], sched: &StallSchedule) -> StallRun {
    let total_frames = pkts.len();
    let mut deliveries: Vec<Arrival> = (0..total_frames)
        .map(|seq| Arrival {
            us: sched(seq),
            seq,
        })
        .collect();
    deliveries.sort_by(|a, b| a.us.total_cmp(&b.us));
    let mut deliveries = deliveries.into_iter().peekable();
    let epoch = Instant::now();
    let at = |us: f64| epoch + Duration::from_secs_f64(us / 1e6);
    let mut mixer = AudioMixer::new();
    let ring = Arc::new(Mutex::new(PlaybackRing::new()));
    let mut pull = timed_output_reader(Arc::clone(&ring), SAMPLE_RATE);
    let mut pcm = [0.0f32; FRAME_FLOATS];
    let mut output = Vec::new();
    let mut active = false;
    let mut mix_deadline = 2_500.0_f64;
    let mut next_mix = mix_deadline;
    let mut next_callback = 5_000.0_f64;
    let end = total_frames as f64 * 10_000.0;

    let mut healthy_silent_cbs = 0usize;
    let mut fault_silent_cbs = 0usize;
    let mut post_recovery_silent_cbs = 0usize;
    let mut silent_2_to_10s = 0usize;
    let mut silent_total = 0usize;
    let mut gaps_at_2s = None;
    let mut gaps_at_4s = None;
    let mut gaps_at_10s = None;
    let mut depth = Vec::with_capacity(total_frames);

    while next_callback < end {
        if active {
            let early_ticks = mixer.early_ticks();
            let available = mix_deadline - 10_000.0 * f64::from(early_ticks);
            if available < next_mix && mixer.ready_to_mix() {
                next_mix = available;
            }
            while let Some(ev) =
                deliveries.next_if(|e| e.us.max(available) < next_mix.min(next_callback))
            {
                mixer.push_packet(HostId::from_u128(1), pkts[ev.seq].clone(), at(ev.us));
                if mixer.ready_to_mix() {
                    next_mix = ev.us.max(available);
                    break;
                }
            }
        }
        if next_mix <= next_callback {
            while let Some(ev) = deliveries.next_if(|e| e.us <= next_mix) {
                mixer.push_packet(HostId::from_u128(1), pkts[ev.seq].clone(), at(ev.us));
            }
            let (buffered, request) = {
                let f = ring.lock().unwrap();
                (f.buffered_pairs(), f.request_pairs)
            };
            let recover = mixer.limit_output_buffer(buffered, request, at(next_mix));
            let stats = mixer.mix_frame(&mut pcm, at(next_mix));
            if stats.active_sources > 0 {
                active = true;
                let mut f = ring.lock().unwrap();
                f.push_mixed(
                    &pcm,
                    mixer.playback_lookahead(),
                    recover,
                    at(next_mix.min(mix_deadline)),
                    at(next_mix),
                    mixer
                        .deadline()
                        .unwrap_or(at(next_mix) + Duration::from_millis(150)),
                );
            }
            if let Some((_, s)) = stats.per_source.first() {
                if next_mix >= 2_000_000.0 && gaps_at_2s.is_none() {
                    gaps_at_2s = Some(s.gap_frames);
                }
                if next_mix >= 4_000_000.0 && gaps_at_4s.is_none() {
                    gaps_at_4s = Some(s.gap_frames);
                }
                if next_mix >= 10_000_000.0 && gaps_at_10s.is_none() {
                    gaps_at_10s = Some(s.gap_frames);
                }
            }
            mix_deadline += 10_000.0;
            next_mix = mix_deadline;
        } else {
            let read = pull(
                480,
                &mut output,
                Some(at(next_callback + 20_000.0)),
                at(next_callback),
            );
            let rms = (output.iter().map(|s| s * s).sum::<f32>() / output.len() as f32).sqrt();
            let audible = read == 480 && rms > 0.05;
            if (500_000.0..2_000_000.0).contains(&next_callback) && !audible {
                healthy_silent_cbs += 1;
            } else if (4_000_000.0..10_000_000.0).contains(&next_callback) && !audible {
                fault_silent_cbs += 1;
            } else if (12_000_000.0..end).contains(&next_callback) && !audible {
                post_recovery_silent_cbs += 1;
            }
            if (2_000_000.0..10_000_000.0).contains(&next_callback) && !audible {
                silent_2_to_10s += 1;
            }
            if next_callback >= 500_000.0 && !audible {
                silent_total += 1;
            }
            let source = mixer
                .source_stats(at(next_callback))
                .first()
                .map_or(0, |(_, s)| s.buffered_pairs);
            depth.push((
                next_callback,
                source + ring.lock().unwrap().buffered_pairs(),
            ));
            next_callback += 10_000.0;
        }
    }

    let s = mixer.source_stats(at(end))[0].1;
    let (fifo_pairs, expired_pairs) = {
        let f = ring.lock().unwrap();
        (f.buffered_pairs(), f.expired_pairs)
    };
    StallRun {
        healthy_silent_cbs,
        fault_silent_cbs,
        post_recovery_silent_cbs,
        silent_2_to_10s,
        silent_total,
        gaps_at_2s: gaps_at_2s.unwrap(),
        gaps_at_10s: gaps_at_10s.unwrap(),
        gaps_4_to_10s: gaps_at_10s.unwrap() - gaps_at_4s.unwrap(),
        gaps_total: s.gap_frames,
        expired_blocks: s.expired_blocks,
        expired_pairs,
        final_depth_pairs: s.buffered_pairs + fifo_pairs,
        depth,
    }
}

/// The link measured on hardware on 2026-12-10: a radio that leaves its channel in episodes.
/// For 3 s it is away for 60 to 95 ms at a time (once for 250 ms) and back for 55 ms, then
/// calm for 2.5 s. Episodes run from 2.0 to 5.0 s and from 7.5 to 10.0 s. Nothing is lost.
fn measured_bursts(seq: usize) -> f64 {
    const AWAY_US: [f64; 8] = [
        80_000.0, 65_000.0, 90_000.0, 75_000.0, 95_000.0, 60_000.0, 85_000.0, 70_000.0,
    ];
    let sent = (seq + 1) as f64 * 10_000.0;
    for (from, until) in [(2_000_000.0, 5_000_000.0), (7_500_000.0, 10_000_000.0)] {
        if !(from..until).contains(&sent) {
            continue;
        }
        let mut away_from = from;
        for dwell in 0.. {
            let away = if dwell == 11 { 250_000.0 } else { AWAY_US[dwell % 8] };
            let back = (away_from + away).min(until);
            if sent < back {
                // Held packets leave together, in order.
                return back + 3_000.0 + (sent - away_from) / 50.0;
            }
            away_from = back + 55_000.0;
            if sent < away_from || away_from >= until {
                break;
            }
        }
    }
    sent + f64::from(noise(seq) % 4_000)
}

/// Paired measurement on the measured burst shape: what the listener loses and how much delay
/// the reserve adds during an episode, between episodes and afterwards. Simulated only.
#[test]
fn measured_bursts_reserve_follows_the_episodes() {
    let pkts = stall_packets();
    let r = stall_run(&pkts, &(Box::new(measured_bursts) as StallSchedule));
    let mean_ms = |from: f64, until: f64| {
        let v: Vec<usize> = r
            .depth
            .iter()
            .filter(|(us, _)| (from..until).contains(us))
            .map(|&(_, d)| d)
            .collect();
        v.iter().sum::<usize>() as f64 / v.len() as f64 / 48.0
    };
    let healthy = mean_ms(1_000_000.0, 2_000_000.0);
    let first = mean_ms(2_500_000.0, 5_000_000.0);
    let quiet_early = mean_ms(5_000_000.0, 6_000_000.0);
    let quiet_late = mean_ms(6_000_000.0, 7_500_000.0);
    let second = mean_ms(8_000_000.0, 10_000_000.0);
    let after_early = mean_ms(10_000_000.0, 13_000_000.0);
    let after_late = mean_ms(13_500_000.0, 18_000_000.0);
    println!(
        "measured_bursts\tsilent_cbs_2_10s {}\tsilent_total {}\tgaps_2_10s {}\tgaps_total {}\texpired_blocks {}\texpired_pairs {}\tdepth_ms healthy {healthy:.1} episode1 {first:.1} quiet_1st_s {quiet_early:.1} quiet_rest {quiet_late:.1} episode2 {second:.1} after_3s {after_early:.1} after_rest {after_late:.1}",
        r.silent_2_to_10s,
        r.silent_total,
        r.gaps_at_10s - r.gaps_at_2s,
        r.gaps_total,
        r.expired_blocks,
        r.expired_pairs,
    );
    assert_eq!(r.healthy_silent_cbs, 0, "healthy period had silence");
    assert_eq!(r.post_recovery_silent_cbs, 0, "silence after the last episode");
    // The pause between two episodes is shorter than the 3 s the reserve is kept, so the
    // second episode starts covered. Restarting the stall count there cost 100 gap frames
    // instead of 85; most of the rest is the two 250 ms holds, which no reserve covers.
    assert!(quiet_late > healthy + 30.0, "the reserve was dropped between episodes");
    assert!(
        r.gaps_at_10s - r.gaps_at_2s <= 90,
        "the second episode paid for its start again: {} gap frames",
        r.gaps_at_10s - r.gaps_at_2s
    );
    // And it is handed back within 3.5 s of the last stall.
    assert!(
        after_late <= healthy + 12.0,
        "the reserve outlived the episode: {after_late:.1} ms against {healthy:.1} ms"
    );
}
