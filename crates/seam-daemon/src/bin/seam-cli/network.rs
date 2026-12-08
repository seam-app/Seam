//! A loopback radio impairment relay. Only the mock hosts advertise its UDP port.
//! TCP retains byte order during stalls. UDP can arrive late, out of order, or never.

#[cfg(windows)]
#[path = "kernel_tcp.rs"]
mod kernel_tcp;

use super::{
    input_trace, Duration, Input, Instant, LatencySummary, MockHandle, NetworkProfile, Stage,
};
use anyhow::{ensure, Result};
use seam_daemon::mock::InjectedEvent;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::sleep_until;

#[derive(Default)]
struct Traffic {
    packets: AtomicU64,
    copies: AtomicU64,
    bytes: AtomicU64,
    drops: AtomicU64,
    tcp_bytes: AtomicU64,
    tcp_recoveries: AtomicU64,
}

struct Link {
    profile: NetworkProfile,
    model: bool,
    #[cfg(windows)]
    sockets: Mutex<Option<std::net::TcpStream>>,
    start: Mutex<Instant>,
    reliable_workload: AtomicBool,
    joiner: Mutex<Option<SocketAddr>>,
    traffic: Traffic,
}

pub(super) struct Relay {
    pub addr: SocketAddr,
    link: Arc<Link>,
    _runtime: tokio::runtime::Runtime,
}

#[derive(Serialize)]
pub(super) struct Report {
    profile: NetworkProfile,
    scenario: &'static str,
    tcp_impairment: &'static str,
    #[cfg(windows)]
    kernel_tcp: kernel_tcp::Counters,
    #[cfg(windows)]
    ack_every_packet: bool,
    #[cfg(windows)]
    #[serde(skip_serializing_if = "Option::is_none")]
    segments: Option<kernel_tcp::Segments>,
    captures: usize,
    capture_rate_hz: f64,
    unrepaired_tail: usize,
    latency_us: LatencySummary,
    /// Time spent waiting for a shared power-save stall to end.
    radio_wait_us: LatencySummary,
    /// For each modeled radio stall containing a capture, time from reopening
    /// until injection covers that capture. Ordered by stall, in microseconds.
    stall_recovery_us: Vec<u64>,
    /// Counterfactual ordered delivery from racing the measured reliable event with an ideal
    /// UDP copy on this radio (zero processing time, separate seeded loss stream).
    #[serde(skip_serializing_if = "Option::is_none")]
    ordered_udp_race_us: Option<LatencySummary>,
    injection_gap_us: LatencySummary,
    gaps_over_16ms: usize,
    gaps_over_33ms: usize,
    latency_over_16ms: usize,
    udp_packets: u64,
    udp_input_copies: u64,
    udp_bytes: u64,
    udp_drops: u64,
    tcp_bytes: u64,
    tcp_recoveries: u64,
    payload_kib_per_s: f64,
}

impl std::fmt::Display for Report {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}/{} (TCP {}): {} captures ({:.1} Hz), {} unrepaired; latency p50/p99/max {:.0}/{:.0}/{:.0} us; gaps >16/33ms {}/{}; UDP {}/{} dropped, {} bytes; TCP {} bytes; {:.2} KiB/s",
            self.profile, self.scenario, self.tcp_impairment, self.captures, self.capture_rate_hz, self.unrepaired_tail,
            self.latency_us.p50_us, self.latency_us.p99_us, self.latency_us.max_us, self.gaps_over_16ms,
            self.gaps_over_33ms, self.udp_drops, self.udp_packets, self.udp_bytes, self.tcp_bytes, self.payload_kib_per_s)
    }
}

// Both lanes stop for the same two 100 ms windows in every scenario. A slower source
// must not encounter an extra outage simply because its last few captures arrive late.
fn resume_at(start: Instant, at: Instant) -> Instant {
    let elapsed = (at - start).as_micros() as u64;
    if elapsed >= 2_800_000 {
        return at;
    }
    let phase = elapsed % 1_400_000;
    if (450_000..550_000).contains(&phase) {
        at + Duration::from_micros(550_000 - phase)
    } else {
        at
    }
}

impl NetworkProfile {
    fn weak(self) -> bool {
        matches!(self, Self::W1 | Self::W2 | Self::W3 | Self::Scan)
    }

    fn radio_ready(self, start: Instant, at: Instant) -> Instant {
        match self {
            Self::Clean | Self::W1 | Self::W3 => at,
            Self::Scan => {
                let elapsed = at.duration_since(start).as_micros() as u64;
                let phase = elapsed % 1_000_000;
                let scan = [400_000, 435_000, 470_000]
                    .into_iter()
                    .find(|offset| (*offset..*offset + 25_000).contains(&phase));
                let blocked = scan.map_or_else(
                    || 8_000u64.saturating_sub(phase % 100_000),
                    |offset| offset + 25_000 - phase,
                );
                at + Duration::from_micros(blocked)
            }
            _ => resume_at(start, at),
        }
    }

    /// One decision per UDP datagram or TCP proxy read in the weak profiles. Each direction
    /// has its own deterministic sequence. The propagation delay applies to both directions.
    fn delivery(self, start: Instant, now: Instant, ordinal: u64, lane: u64) -> (Instant, bool) {
        let random = noise(17 + ordinal * 13 + lane * 3);
        let (delay_us, lost) = match self {
            Self::W1 => ((random >> 16) % 10_001, random % 1000 < 5),
            Self::W2 | Self::Scan => {
                let burst = (now - start).as_millis() % 400 < 100;
                (
                    if burst { (random >> 16) % 30_001 } else { 0 },
                    random % 100 < 2,
                )
            }
            Self::W3 => {
                // One interior burst per 80 packets, exactly 12 lost in three blocks.
                let block = (ordinal - 1) / 80;
                let len = 3 + block % 3;
                let first = 1 + noise(block + lane) % (79 - len);
                let lost = (first..first + len).contains(&((ordinal - 1) % 80));
                (
                    20_000 + if ordinal.is_multiple_of(11) { 8_000 } else { 0 },
                    lost,
                )
            }
            _ => unreachable!("weak profile"),
        };
        let arrival = now + Duration::from_micros(delay_us);
        (
            self.radio_ready(start, now)
                .max(self.radio_ready(start, arrival)),
            lost,
        )
    }
}

// Read ahead while an earlier chunk is in flight. Serial sleeps in a read/write loop would
// charge every chunk the entire one-way delay again, even on a lossless pipelined stream.
async fn weak_stream(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    link: &Link,
    lane: u64,
) -> std::io::Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(Instant, Vec<u8>)>(128);
    let read = async move {
        let mut epoch = None;
        let mut ordinal = 0;
        let mut buf = [0; 8192];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            let start = *link.start.lock().expect("relay clock");
            if epoch != Some(start) {
                ordinal = 0;
                epoch = Some(start);
            }
            ordinal += 1;
            let (mut due, lost) = link.profile.delivery(start, Instant::now(), ordinal, lane);
            if lost {
                // An explicit RTO sensitivity model. The proxy sees encrypted byte chunks,
                // whereas kernel segment boundaries, retransmissions and ACKs are invisible.
                due = link
                    .profile
                    .radio_ready(start, due + Duration::from_millis(200));
                link.traffic.tcp_recoveries.fetch_add(1, Ordering::Relaxed);
            }
            if tx.send((due, buf[..n].to_vec())).await.is_err() {
                return Ok(());
            }
        }
    };
    let write = async move {
        while let Some((due, bytes)) = rx.recv().await {
            if due > Instant::now() {
                sleep_until(due.into()).await;
            }
            writer.write_all(&bytes).await?;
            link.traffic
                .tcp_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        writer.shutdown().await
    };
    tokio::try_join!(read, write)?;
    Ok(())
}

async fn stream(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    link: Arc<Link>,
    lane: u64,
) -> std::io::Result<()> {
    if link.profile.weak() && link.model {
        return weak_stream(reader, writer, &link, lane).await;
    }
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return writer.shutdown().await;
        }
        if !link.profile.weak() && link.profile != NetworkProfile::Clean {
            let start = *link.start.lock().expect("relay clock");
            let now = Instant::now();
            let at = resume_at(start, now);
            if at > now {
                sleep_until(at.into()).await;
            }
        }
        writer.write_all(&buf[..n]).await?;
        link.traffic
            .tcp_bytes
            .fetch_add(n as u64, Ordering::Relaxed);
    }
}

async fn tcp(listener: TcpListener, owner: SocketAddr, link: Arc<Link>) -> std::io::Result<()> {
    loop {
        let (client, _) = listener.accept().await?;
        let server = TcpStream::connect(owner).await?;
        client.set_nodelay(true)?;
        server.set_nodelay(true)?;
        #[cfg(windows)]
        let client = {
            // Retain the most recently established relay connection (join is followed by member).
            let client = client.into_std()?;
            *link.sockets.lock().expect("relay TCP sockets") = Some(client.try_clone()?);
            TcpStream::from_std(client)?
        };
        let (cr, cw) = client.into_split();
        let (sr, sw) = server.into_split();
        tokio::spawn(stream(cr, sw, link.clone(), 3));
        tokio::spawn(stream(sr, cw, link.clone(), 4));
    }
}

fn noise(mut x: u64) -> u64 {
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    x ^ (x >> 31)
}

// The same source pause reaches the sink later by the one-way latency. Match pauses by
// the capture ordinals delivered in this injection, even after several lost datagrams.
fn active_gap(
    injection_gap: Duration,
    captures: std::ops::Range<usize>,
    pauses: &[(usize, Duration)],
) -> Duration {
    let idle = pauses
        .iter()
        .filter(|(i, _)| captures.contains(i))
        .map(|(_, d)| *d)
        .sum();
    injection_gap.saturating_sub(idle)
}

async fn udp(socket: UdpSocket, owner: SocketAddr, link: Arc<Link>) -> std::io::Result<()> {
    let mut pending = BinaryHeap::new();
    let mut buf = [0; 2048];
    let mut index = [0u64; 6]; // Forward motion, keepalive, reverse UDP, TCP (3/4), forward copies (5).
    let mut epoch = *link.start.lock().expect("relay clock");
    loop {
        let due = pending.peek().map(|Reverse((at, _, _))| *at);
        tokio::select! {
            biased;
            _ = async { if let Some(at) = due { sleep_until(at).await; } }, if due.is_some() => {
                let Reverse((_, dst, bytes)): Reverse<(_, SocketAddr, Vec<u8>)> = pending.pop().unwrap();
                socket.send_to(&bytes, dst).await?;
            }
            result = socket.recv_from(&mut buf) => {
                let (len, src) = result?;
                let Some(joiner) = *link.joiner.lock().expect("relay endpoint") else { continue };
                let dst = if src == joiner { owner } else if src == owner { joiner } else { continue };
                let start = *link.start.lock().expect("relay clock");
                if start != epoch { index = [0; 6]; epoch = start; }
                let now = Instant::now();
                // Exclusive workloads distinguish encrypted copies from equally sized motion.
                let class = if src == owner { 2 } else if len == 36 { 1 }
                    else if link.reliable_workload.load(Ordering::Relaxed) {
                        link.traffic.copies.fetch_add(1, Ordering::Relaxed);
                        5
                    } else { 0 };
                index[class] += 1;
                let ordinal = index[class];
                let duplicate = link.profile == NetworkProfile::Duplicate && class == 0 && ordinal.is_multiple_of(8);
                for copy in 0..=u64::from(duplicate) {
                    let at = now + Duration::from_millis(copy);
                    let mut due = at;
                    link.traffic.packets.fetch_add(1, Ordering::Relaxed);
                    link.traffic.bytes.fetch_add(len as u64, Ordering::Relaxed);
                    if link.profile.weak() {
                        let (arrival, lost) = link.profile.delivery(start, at, ordinal, class as u64);
                        if lost {
                            link.traffic.drops.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        due = arrival;
                    } else if link.profile != NetworkProfile::Clean {
                        let t = (at - start).as_millis() as u64;
                        let random = noise(17 + ordinal * 13 + class as u64 * 3 + copy);
                        if random % 100 < 1 + (t / 500) % 3 {
                            link.traffic.drops.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        if t % 400 < 100 {
                            due += Duration::from_micros((random >> 16) % 30_001);
                        }
                        due = resume_at(start, due).max(resume_at(start, at));
                    }
                    if due <= Instant::now() {
                        socket.send_to(&buf[..len], dst).await?;
                    } else {
                        pending.push(Reverse((due.into(), dst, buf[..len].to_vec())));
                    }
                }
            }
        }
    }
}

impl Relay {
    pub fn start(
        owner: SocketAddr,
        owner_udp: SocketAddr,
        profile: NetworkProfile,
    ) -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let (listener, socket) = runtime.block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let socket = UdpSocket::bind("127.0.0.1:0").await?;
            Ok::<_, std::io::Error>((listener, socket))
        })?;
        let addr = listener.local_addr()?;
        input_trace::LOOPBACK_RELAY_PORT.store(socket.local_addr()?.port(), Ordering::Relaxed);
        let model = match std::env::var("SEAM_INPUT_TCP").as_deref() {
            Ok("model") => true,
            Ok("kernel") | Err(std::env::VarError::NotPresent) => false,
            _ => anyhow::bail!("SEAM_INPUT_TCP must be kernel or model"),
        };
        #[cfg(not(windows))]
        ensure!(
            !profile.weak() || model,
            "kernel impairment requires the Windows packet shim"
        );
        let link = Arc::new(Link {
            profile,
            model,
            #[cfg(windows)]
            sockets: Mutex::new(None),
            start: Mutex::new(Instant::now()),
            reliable_workload: Default::default(),
            joiner: Mutex::new(None),
            traffic: Traffic::default(),
        });
        runtime.spawn(tcp(listener, owner, link.clone()));
        runtime.spawn(udp(socket, owner_udp, link.clone()));
        Ok(Self {
            addr,
            link,
            _runtime: runtime,
        })
    }

    pub fn set_joiner(&self, addr: SocketAddr) {
        *self.link.joiner.lock().expect("relay endpoint") = Some(addr);
    }

    pub fn measure(&self, source: &MockHandle, target: &MockHandle) -> Result<Vec<Report>> {
        #[cfg(windows)]
        let client = self
            .link
            .sockets
            .lock()
            .expect("relay TCP sockets")
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing relay socket"))?;
        #[cfg(windows)]
        let tcp_source = input_trace::LOOPBACK_TCP_SOURCE
            .lock()
            .expect("mock source socket")
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing source socket"))?;
        #[cfg(windows)]
        let ack_every_packet = match std::env::var("SEAM_INPUT_ACK_EVERY_PACKET").as_deref() {
            Ok("1") => true,
            Ok("0") | Err(std::env::VarError::NotPresent) => false,
            _ => anyhow::bail!("SEAM_INPUT_ACK_EVERY_PACKET must be 0 or 1"),
        };
        #[cfg(windows)]
        {
            ensure!(
                tcp_source.local_addr()? == client.peer_addr()?
                    && tcp_source.peer_addr()? == client.local_addr()?,
                "relay TCP tuple mismatch"
            );
            if ack_every_packet {
                kernel_tcp::ack_every_packet(&client)?;
                kernel_tcp::ack_every_packet(&tcp_source)?;
            }
        }
        #[cfg(windows)]
        let shim = if self.link.profile.weak() && !self.link.model {
            Some(kernel_tcp::Shim::start(
                &client,
                self.link.clone(),
                self._runtime.handle(),
            )?)
        } else {
            None
        };
        let mut reports = Vec::new();
        let only = std::env::var("SEAM_INPUT_SCENARIO").ok();
        for (name, input, count, ms) in [
            ("motion_1000hz", Input::Motion, 3200, 1),
            ("motion_stop_start", Input::MotionBursts, 2048, 1),
            ("keys", Input::Keys, 800, 4),
            ("buttons", Input::Buttons, 800, 4),
            ("scroll", Input::Scroll, 800, 4),
        ] {
            if only.as_deref().is_some_and(|scenario| scenario != name) {
                continue;
            }
            #[cfg(windows)]
            let kernel_before = kernel_tcp::Counters::read(&tcp_source, &client)?;
            #[cfg(windows)]
            if let Some(shim) = &shim {
                shim.reset();
            }
            let traffic = &self.link.traffic;
            let start = Instant::now();
            self.link.reliable_workload.store(!input.motion(), Ordering::Relaxed);
            *self.link.start.lock().expect("relay clock") = start;
            let counters = [
                &traffic.packets,
                &traffic.bytes,
                &traffic.drops,
                &traffic.tcp_bytes,
                &traffic.tcp_recoveries,
                &traffic.copies,
            ];
            let before = counters.map(|c| c.load(Ordering::Relaxed));
            target.clear_injected();
            input_trace::start(count);
            let period = Duration::from_millis(ms);
            let mut next = Instant::now();
            for i in 0..count {
                if input.pause_before(i) {
                    next = Instant::now() + Duration::from_millis(16);
                }
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                next = (next + period).max(Instant::now() + period / 2);
                input_trace::mark(Stage::Capture, 0);
                ensure!(source.emit(input.event(i)), "{name}: rejected capture");
            }
            // A common observation window includes the largest modeled RTO plus radio stall.
            std::thread::sleep(Duration::from_millis(400));
            // A real timeout can exceed the common 400 ms observation window.
            // Keep capture-to-injection timestamps for the isolated final release too.
            #[cfg(windows)]
            if shim.is_some() && !input.motion() {
                ensure!(
                    target
                        .wait_for_injected(Duration::from_secs(8), |ev| input.delivered(ev, count)),
                    "{name}: kernel TCP drain timed out"
                );
            }
            let marks = input_trace::finish();
            #[cfg(windows)]
            let kernel_tcp = kernel_tcp::Counters::read(&tcp_source, &client)?.since(kernel_before);
            #[cfg(windows)]
            let segments = shim.as_ref().map(|shim| shim.report()).transpose()?;
            let elapsed = start.elapsed();
            let [udp_packets, udp_bytes, udp_drops, tcp_bytes, tcp_recoveries, udp_input_copies] =
                std::array::from_fn(|i| counters[i].load(Ordering::Relaxed) - before[i]);
            let capture = &marks[Stage::Capture as usize];
            let inject = &marks[Stage::Inject as usize];
            let events = target.injected();
            ensure!(
                capture.len() == count && events.len() == inject.len(),
                "{name}: trace mismatch"
            );
            if !input.motion() {
                ensure!(
                    input.delivered(&events, count),
                    "{name}: reliable transitions changed"
                );
            }
            let mut total = Vec::with_capacity(count);
            let mut gaps = Vec::new();
            let pauses: Vec<_> = (1..count)
                .filter(|&i| input.pause_before(i))
                .map(|i| (i, (capture[i].1 - capture[i - 1].1).saturating_sub(period)))
                .collect();
            let mut first = 0;
            let mut stall_recovery_us = Vec::new();
            let mut last_open = None;
            for (j, &(delta, at)) in inject.iter().enumerate() {
                let n = if input.motion() {
                    ensure!(
                        matches!(events[j], InjectedEvent::MoveRel { dx, dy: 0.0 }
                            if dx == delta as f64 && delta > 0 && delta <= count as u64),
                        "{name}: invalid injected displacement"
                    );
                    delta as usize
                } else {
                    1
                };
                let end = first + n;
                ensure!(
                    end <= count && capture[end - 1].1 <= at,
                    "{name}: injection ahead of capture"
                );
                if j > 0 {
                    gaps.push(
                        active_gap(at - inject[j - 1].1, first..end, &pauses).as_micros() as u64,
                    );
                }
                total.extend(
                    capture[first..end]
                        .iter()
                        .map(|(_, start)| (at - *start).as_micros() as u64),
                );
                for &(_, sent) in &capture[first..end] {
                    let open = self.link.profile.radio_ready(start, sent);
                    let window = (open - start).as_micros();
                    if open > sent && last_open != Some(window) {
                        stall_recovery_us
                            .push(at.saturating_duration_since(open).as_micros() as u64);
                        last_open = Some(window);
                    }
                }
                first = end;
            }
            ensure!(udp_packets > 0 && tcp_bytes > 0, "{name}: relay bypassed");
            ensure!(first > 0, "{name}: no injected input");
            let unrepaired_tail = count - first;
            let radio_wait = capture
                .iter()
                .map(|&(_, at)| (self.link.profile.radio_ready(start, at) - at).as_micros() as u64)
                .collect::<Vec<_>>();
            let ordered_udp_race_us =
                (self.link.model && self.link.profile.weak() && !input.motion()).then(|| {
                    let mut preceding = start;
                    let mut samples = Vec::with_capacity(count);
                    for (i, (&(_, sent), &(_, injected))) in capture.iter().zip(inject).enumerate()
                    {
                        let (copy, lost) = self.link.profile.delivery(start, sent, i as u64 + 1, 5);
                        let first = if lost { injected } else { injected.min(copy) };
                        preceding = preceding.max(first);
                        samples.push((preceding - sent).as_micros() as u64);
                    }
                    LatencySummary::from_samples(&samples)
                });
            reports.push(Report {
                profile: self.link.profile,
                scenario: name,
                stall_recovery_us,
                tcp_impairment: if !self.link.profile.weak() {
                    if self.link.profile == NetworkProfile::Clean {
                        "none"
                    } else {
                        "stream_stalls"
                    }
                } else if self.link.model {
                    "stream_rto_model"
                } else {
                    "kernel_segments"
                },
                #[cfg(windows)]
                kernel_tcp,
                #[cfg(windows)]
                ack_every_packet,
                #[cfg(windows)]
                segments,
                captures: count,
                capture_rate_hz: (count - 1) as f64
                    / (capture[count - 1].1 - capture[0].1).as_secs_f64(),
                unrepaired_tail,
                latency_us: LatencySummary::from_samples(&total),
                radio_wait_us: LatencySummary::from_samples(&radio_wait),
                ordered_udp_race_us,
                injection_gap_us: LatencySummary::from_samples(&gaps),
                gaps_over_16ms: gaps.iter().filter(|&&v| v > 16_000).count(),
                gaps_over_33ms: gaps.iter().filter(|&&v| v > 33_000).count(),
                latency_over_16ms: total.iter().filter(|&&v| v > 16_000).count(),
                udp_packets,
                udp_input_copies,
                udp_bytes,
                udp_drops,
                tcp_bytes,
                tcp_recoveries,
                payload_kib_per_s: (udp_bytes + tcp_bytes) as f64 / 1024.0 / elapsed.as_secs_f64(),
            });
            if unrepaired_tail > 0 {
                // A reliable event carries the current motion checkpoint. Settle it outside the next trace.
                for i in 0..2 {
                    ensure!(source.emit(Input::Keys.event(i)), "checkpoint rejected");
                }
                ensure!(
                    target.wait_for_injected(Duration::from_secs(2), |ev| ev
                        .last()
                        .is_some_and(|e| Input::Keys.matches(1, e))
                        && Input::Motion.delivered(ev, count)),
                    "missing reliable motion checkpoint"
                );
            }
        }
        ensure!(!reports.is_empty(), "unknown SEAM_INPUT_SCENARIO");
        Ok(reports)
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        input_trace::LOOPBACK_RELAY_PORT.store(0, Ordering::Relaxed);
        #[cfg(windows)]
        input_trace::LOOPBACK_TCP_SOURCE
            .lock()
            .expect("mock source socket")
            .take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_includes_open_gaps_between_dwells() {
        let start = Instant::now();
        for (ms, expected) in [
            (102, 108),
            (409, 425),
            (430, 430),
            (440, 460),
            (1469, 1469),
        ] {
            let at = start + Duration::from_millis(ms);
            assert_eq!(
                NetworkProfile::Scan.radio_ready(start, at),
                start + Duration::from_millis(expected)
            );
        }
    }

    #[test]
    fn congested_profile_loses_bursts_and_can_reverse_arrival_order() {
        let now = Instant::now();
        let mut lengths = Vec::new();
        let mut run = 0;
        for ordinal in 1..=240 {
            let (_, lost) = NetworkProfile::W3.delivery(now, now, ordinal, 0);
            if lost {
                run += 1;
            } else if run > 0 {
                lengths.push(run);
                run = 0;
            }
        }
        assert_eq!(lengths, [3, 4, 5]);
        let (older, _) = NetworkProfile::W3.delivery(now, now, 11, 0);
        let (newer, _) = NetworkProfile::W3.delivery(now, now + Duration::from_millis(2), 12, 0);
        assert!(newer < older);
        assert_eq!(newer - now, Duration::from_millis(22));
    }

    #[test]
    fn a_power_save_freeze_spanning_a_pause_is_still_visible() {
        let ms = Duration::from_millis;
        let pauses = [(32, ms(15)), (64, ms(15))];
        assert_eq!(active_gap(ms(100), 31..66, &pauses), ms(70));
        assert_eq!(active_gap(ms(17), 32..33, &pauses), ms(2));
        assert_eq!(active_gap(ms(17), 33..34, &pauses), ms(17));
    }

    #[test]
    fn slower_sources_encounter_the_same_two_radio_outages() {
        let start = Instant::now();
        for (ms, release) in [
            (449, 449),
            (450, 550),
            (549, 550),
            (550, 550),
            (1850, 1950),
            (1949, 1950),
            (3250, 3250),
        ] {
            assert_eq!(
                resume_at(start, start + Duration::from_millis(ms)),
                start + Duration::from_millis(release)
            );
        }
    }
}
