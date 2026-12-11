//! Loopback-only extension of the input relay. TCP keeps byte order, UDP can reorder.
//! All three lanes reserve serialization time on the same per-direction simulated radio.

use super::*;
use std::io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::time::sleep_until;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Profile {
    Clean,
    W1,
    W2,
    W3,
}

pub(super) struct Radio {
    profile: Profile,
    start: Instant,
    pub down: AtomicBool,
    pub udp_down: AtomicBool,
    next: [Mutex<Instant>; 2],
    pub input: [AtomicU64; 2],
    pub drops: [AtomicU64; 2],
    pub bytes: AtomicU64,
    control_waits: Mutex<Vec<(Instant, u64, u64)>>,
}

fn relay_bind() -> &'static str {
    if std::env::var_os("SEAM_MDNS_ROAM").is_some() {
        "127.0.0.2:0"
    } else {
        "127.0.0.1:0"
    }
}

impl Radio {
    pub fn new(profile: Profile) -> Arc<Self> {
        let now = Instant::now();
        Arc::new(Self {
            profile,
            start: now,
            down: false.into(),
            udp_down: false.into(),
            next: std::array::from_fn(|_| Mutex::new(now)),
            input: Default::default(),
            drops: Default::default(),
            bytes: 0.into(),
            control_waits: Mutex::default(),
        })
    }

    fn schedule(
        &self,
        dir: usize,
        ordinal: u64,
        len: usize,
        tcp: bool,
    ) -> Option<(Instant, Duration)> {
        let now = Instant::now();
        if self.profile == Profile::Clean {
            return Some((now, Duration::ZERO));
        }
        let scale = 1 + dir as u64;
        let mut x = ordinal.wrapping_mul(0x9e3779b97f4a7c15).wrapping_add(scale);
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        let random = x ^ (x >> 27);
        let phase = self.start.elapsed().as_millis() as u64;
        let (delay_us, lost) = match self.profile {
            Profile::W1 => (random % 10_001, ordinal % 200 == 113),
            Profile::W2 => (
                if phase % 400 < 100 {
                    random % 30_001
                } else {
                    0
                },
                ordinal % 50 == 23,
            ),
            Profile::W3 => (
                20_000 + if ordinal % 8 == 1 { 4_000 } else { 0 },
                (35..35 + 3 + (ordinal / 80) % 3).contains(&(ordinal % 80)),
            ),
            Profile::Clean => unreachable!(),
        };
        if lost && !tcp {
            return None;
        }
        let mut next = self.next[dir].lock().unwrap();
        // 40 Mbit/s. TCP has a bounded read-ahead queue in each direction.
        *next = (*next).max(now) + Duration::from_secs_f64(len as f64 / 5e6);
        let mut due = *next + Duration::from_micros(delay_us);
        if lost {
            due += Duration::from_millis(40);
        }
        if self.profile == Profile::W2 {
            let phase = due.duration_since(self.start).as_millis() as u64 % 1400;
            if (450..550).contains(&phase) {
                due += Duration::from_millis(550 - phase);
            }
        }
        Some((due, *next - now))
    }

    pub async fn tcp(self: &Arc<Self>, target: SocketAddr, control: bool) -> SocketAddr {
        let bind = relay_bind();
        let listener = TcpListener::bind(bind).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let radio = self.clone();
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                if radio.down.load(Ordering::Acquire) {
                    continue;
                }
                let outbound = tokio::net::TcpSocket::new_v4().unwrap();
                outbound.bind(bind.parse().unwrap()).unwrap();
                let Ok(server) = outbound.connect(target).await else {
                    continue;
                };
                client.set_nodelay(true).unwrap();
                server.set_nodelay(true).unwrap();
                let (cr, cw) = client.into_split();
                let (sr, sw) = server.into_split();
                tokio::spawn(pipe(cr, sw, radio.clone(), 0, control));
                tokio::spawn(pipe(sr, cw, radio.clone(), 1, false));
            }
        });
        addr
    }

    pub async fn udp(self: &Arc<Self>, a: SocketAddr, b: SocketAddr) -> u16 {
        let sock = Arc::new(UdpSocket::bind(relay_bind()).await.unwrap());
        let port = sock.local_addr().unwrap().port();
        let radio = self.clone();
        tokio::spawn(async move {
            let mut buf = [0; 2048];
            let mut ordinals = [[0; 2]; 2];
            while let Ok((len, src)) = sock.recv_from(&mut buf).await {
                // Audio uses a separate TX port. The workload sends audio from A only.
                let dir = usize::from(src == b);
                let dst = if dir == 0 { b } else { a };
                let audio = src != a && src != b;
                let ordinal = &mut ordinals[dir][usize::from(audio)];
                *ordinal += 1;
                if !audio {
                    radio.input[dir].fetch_add(1, Ordering::Relaxed);
                }
                radio.bytes.fetch_add(len as u64, Ordering::Relaxed);
                if radio.down.load(Ordering::Acquire) || radio.udp_down.load(Ordering::Acquire) {
                    continue;
                }
                let Some((due, _)) = radio.schedule(dir, *ordinal, len, false) else {
                    if !audio {
                        radio.drops[dir].fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                };
                let sock = sock.clone();
                let packet = buf[..len].to_vec();
                let radio = radio.clone();
                tokio::spawn(async move {
                    if due > Instant::now() {
                        sleep_until(due.into()).await;
                    }
                    if !radio.down.load(Ordering::Acquire)
                        && !radio.udp_down.load(Ordering::Acquire)
                    {
                        let _ = sock.send_to(&packet, dst).await;
                    }
                });
            }
        });
        port
    }

    pub fn print_control_waits(&self, loaded: bool, start: Instant) {
        let (airtime, ordered): (Vec<_>, Vec<_>) =
            std::mem::take(&mut *self.control_waits.lock().unwrap())
                .into_iter()
                .filter(|(at, _, _)| *at >= start)
                .map(|(_, air, order)| (air, order))
                .unzip();
        let p99 = |us: &[u64]| LatencySummary::from_samples(us).p99_us / 1000.0;
        println!(
            "RADIO {:?} loaded={loaded} reads={} serialization_p99_ms={:.3} tcp_order_p99_ms={:.3}",
            self.profile,
            airtime.len(),
            p99(&airtime),
            p99(&ordered)
        );
    }

    /// Align paired workloads to the same phase of both periodic W2 impairments.
    pub async fn align_window(&self) {
        if self.profile == Profile::W2 {
            if let Ok(phase) = std::env::var("SEAM_WINDOW_PHASE_MS") {
                let phase: u64 = phase.parse().unwrap();
                assert!(phase < 2800);
                let elapsed_ms = self.start.elapsed().as_millis() as u64;
                let next_ms = (elapsed_ms / 2800 + 1) * 2800 + phase;
                sleep_until((self.start + Duration::from_millis(next_ms)).into()).await;
            }
        }
    }
}

async fn pipe(
    mut reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    radio: Arc<Radio>,
    dir: usize,
    control: bool,
) -> io::Result<()> {
    let (tx, mut rx) = mpsc::channel(4);
    let sender = radio.clone();
    let read = async move {
        let mut bytes = [0; 32768];
        let mut ordinal = 0;
        let mut previous = Instant::now();
        loop {
            let n = reader.read(&mut bytes).await?;
            if n == 0 {
                return Ok(());
            }
            ordinal += 1;
            let (due, airtime) = sender.schedule(dir, ordinal, n, true).unwrap();
            if control {
                if TRACE_FOCUS.load(Ordering::Relaxed) {
                    sender.control_waits.lock().unwrap().push((
                        Instant::now(),
                        airtime.as_micros() as u64,
                        previous.saturating_duration_since(due).as_micros() as u64,
                    ));
                }
                previous = previous.max(due);
            }
            if tx.send((due, bytes[..n].to_vec())).await.is_err() {
                return Ok(());
            }
        }
    };
    let write = async move {
        while let Some((due, bytes)) = rx.recv().await {
            if due > Instant::now() {
                sleep_until(due.into()).await;
            }
            while radio.down.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            writer.write_all(&bytes).await?;
            radio.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        writer.shutdown().await
    };
    tokio::try_join!(read, write)?;
    Ok(())
}
