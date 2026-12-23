//! Test only: a network between two real engines that can be made to misbehave.
//!
//! Engines in a test talk over loopback. This puts a relay between two of them, on loopback
//! addresses of its own, and carries their control stream (TCP) and their datagrams (UDP)
//! separately, each direction on its own, so that a test can take the radio away, go silent
//! in one direction, block UDP only, stall the stream only, duplicate and reorder datagrams,
//! reset connections or move one computer to another address. Nothing here is a real radio:
//! it is a model, and only as true as what was put into it.
//!
//! How it stays invisible to the engines: computer A listens on `ip_a:pa` and B on `ip_b:pb`
//! (TCP and UDP share the port number). The relay has a face towards A that looks like B
//! (`face_a:pb`) and a face towards B that looks like A (`face_b:pa`). A dials `face_a:pb`;
//! the relay connects on to B from `face_b`, so B sees its peer at `face_b` and sends its
//! datagrams to `face_b:pa`, where the relay's other face is listening.

use std::collections::BinaryHeap;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The first retransmission of a segment that got no answer, in the model: 300 ms, the
/// smallest wait Windows uses on a local network. Each further one waits twice as long.
pub(crate) const TCP_FIRST_RETRANSMIT: Duration = Duration::from_millis(300);

/// A radio that keeps leaving: the shape measured on hardware (`link_profile::awdl_ready`).
#[derive(Debug, Clone)]
pub(crate) struct Radio {
    pub start: Instant,
    pub session: Range<u64>,
    pub long: Range<u64>,
}

impl Radio {
    fn ready(&self, at: Instant) -> Instant {
        crate::link_profile::awdl_ready(self.start, at, &self.session, &self.long)
    }
}

/// What is wrong with one direction of the link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct DirFaults {
    /// Datagrams in this direction are lost.
    pub udp_closed: bool,
    /// The control stream in this direction stands still: nothing is lost, nothing arrives.
    pub tcp_closed: bool,
    /// Every datagram arrives twice.
    pub udp_dup: bool,
    /// Every other datagram arrives behind the one sent after it.
    pub udp_reorder: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Faults {
    pub a_to_b: DirFaults,
    pub b_to_a: DirFaults,
    /// The radio's absences hold every lane in both directions; nothing is lost.
    pub radio: Option<Radio>,
    /// No new connection gets through, as to an address nobody answers at. Also the case
    /// whenever the stream is closed in either direction (a handshake needs both).
    pub no_new_connections: bool,
    /// Off: a stream that was standing still moves again the moment it is opened. On (the
    /// default of [`FaultLink::start`]): it moves at the sender's next retransmission.
    pub tcp_backoff: bool,
}

impl Faults {
    /// Both lanes, both directions.
    pub fn silence(&mut self, on: bool) {
        for dir in [&mut self.a_to_b, &mut self.b_to_a] {
            dir.udp_closed = on;
            dir.tcp_closed = on;
        }
    }

    fn dir(&self, a_to_b: bool) -> DirFaults {
        if a_to_b {
            self.a_to_b
        } else {
            self.b_to_a
        }
    }

    fn dials_blocked(&self) -> bool {
        self.no_new_connections || self.a_to_b.tcp_closed || self.b_to_a.tcp_closed
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LinkStats {
    /// Control connections that got through the relay since it started.
    pub connections: u64,
    pub udp_forwarded: u64,
    pub udp_dropped: u64,
}

struct State {
    faults: Faults,
    /// When the stream in each direction (`[a_to_b, b_to_a]`) was last opened again.
    tcp_opened_at: [Instant; 2],
    /// Bumped by [`FaultLink::reset`]: every relayed connection older than this is closed.
    reset_gen: u64,
    /// The face towards A (where A reaches B). Changes when B "moves to another address".
    face_a: Ipv4Addr,
    face_a_gen: u64,
}

struct Inner {
    a: SocketAddr,
    b: SocketAddr,
    face_b: Ipv4Addr,
    state: Mutex<State>,
    stop: AtomicBool,
    connections: AtomicU64,
    udp_forwarded: AtomicU64,
    udp_dropped: AtomicU64,
    /// Every direction of every relayed connection that is not over.
    streams: Mutex<Vec<Arc<StreamLane>>>,
}

/// One direction of one relayed connection.
#[derive(Default)]
struct StreamLane {
    /// Chunks taken from the sender and not yet given to the receiver.
    waiting: AtomicUsize,
    /// The connection is over: what still waited is lost with it.
    over: AtomicBool,
}

pub(crate) struct FaultLink {
    inner: Arc<Inner>,
}

fn v4(addr: SocketAddr) -> Ipv4Addr {
    match addr.ip() {
        IpAddr::V4(ip) => ip,
        IpAddr::V6(_) => panic!("the fault link is IPv4 loopback only"),
    }
}

impl FaultLink {
    /// A relay between the computers listening at `a` and `b`. `net` (1 to 250) must be unique
    /// among the links alive in this process: it picks the relay's own loopback addresses.
    pub fn start(a: SocketAddr, b: SocketAddr, net: u8) -> Self {
        let (face_a, face_b) = super::ports::faces(net);
        let now = Instant::now();
        let inner = Arc::new(Inner {
            a,
            b,
            face_b,
            state: Mutex::new(State {
                faults: Faults { tcp_backoff: true, ..Faults::default() },
                tcp_opened_at: [now; 2],
                reset_gen: 0,
                face_a,
                face_a_gen: 0,
            }),
            stop: AtomicBool::new(false),
            connections: AtomicU64::new(0),
            udp_forwarded: AtomicU64::new(0),
            udp_dropped: AtomicU64::new(0),
            streams: Mutex::new(Vec::new()),
        });
        // Datagrams: one socket per face. What arrives at one face leaves from the other.
        let udp_b = Arc::new(UdpSocket::bind((face_b, a.port())).expect("fault link: face towards B"));
        udp_b.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let udp_a = Arc::new(Mutex::new(Self::bind_face_a_udp(face_a, b.port())));
        for a_to_b in [true, false] {
            let (inner, udp_a, udp_b) = (inner.clone(), udp_a.clone(), udp_b.clone());
            std::thread::Builder::new()
                .name("seam-fault-udp".into())
                .spawn(move || udp_lane(inner, udp_a, udp_b, a_to_b))
                .expect("fault link thread");
        }
        // The stream: one listener per face.
        for towards_a in [true, false] {
            let inner = inner.clone();
            std::thread::Builder::new()
                .name("seam-fault-accept".into())
                .spawn(move || accept_loop(inner, towards_a))
                .expect("fault link thread");
        }
        Self { inner }
    }

    fn bind_face_a_udp(face_a: Ipv4Addr, port: u16) -> Arc<UdpSocket> {
        let socket = UdpSocket::bind((face_a, port)).expect("fault link: face towards A");
        socket.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        Arc::new(socket)
    }

    /// The address at which A reaches B.
    pub fn toward_a(&self) -> SocketAddr {
        let face = self.inner.state.lock().unwrap().face_a;
        SocketAddr::new(IpAddr::V4(face), self.inner.b.port())
    }

    /// The address at which B reaches A.
    pub fn toward_b(&self) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(self.inner.face_b), self.inner.a.port())
    }

    pub fn set(&self, change: impl FnOnce(&mut Faults)) {
        let mut state = self.inner.state.lock().unwrap();
        let before = state.faults.clone();
        change(&mut state.faults);
        let now = Instant::now();
        if before.a_to_b.tcp_closed && !state.faults.a_to_b.tcp_closed {
            state.tcp_opened_at[0] = now;
        }
        if before.b_to_a.tcp_closed && !state.faults.b_to_a.tcp_closed {
            state.tcp_opened_at[1] = now;
        }
    }

    /// Close every connection that runs through the relay, at both ends.
    pub fn reset(&self) {
        self.inner.state.lock().unwrap().reset_gen += 1;
    }

    /// B gets another address: A's connections and datagrams to the old one go nowhere, B's own
    /// connections end (its address is gone), and B is reachable at the returned address.
    pub fn move_b(&self) -> SocketAddr {
        {
            let mut state = self.inner.state.lock().unwrap();
            let [n0, n1, n2, n3] = state.face_a.octets();
            // The engines already own their ports. Pick a fresh usable face for this port.
            let port = self.inner.b.port();
            let mut next = n3;
            loop {
                next = next.checked_add(2).expect("fault link exhausted its loopback faces");
                let face = Ipv4Addr::new(n0, n1, n2, next);
                match super::ports::probe(face, port) {
                    Ok(()) => {
                        state.face_a = face;
                        break;
                    }
                    Err(error) if next == 255 => panic!("cannot bind moved face {face}:{port}: {error}"),
                    Err(_) => continue,
                }
            }
            state.face_a_gen += 1;
            state.reset_gen += 1;
        }
        self.toward_a()
    }

    /// Whether the relay holds bytes of the control stream that a computer has sent and the other
    /// has not been given yet: a stream that stands still, or one that waits for the sender's
    /// next retransmission after it was opened again. What a connection that has ended still
    /// held does not count: it is lost, and both computers learn that the connection is gone.
    pub fn stream_in_flight(&self) -> bool {
        self.inner
            .streams
            .lock()
            .unwrap()
            .iter()
            .any(|lane| !lane.over.load(Ordering::Acquire) && lane.waiting.load(Ordering::Acquire) > 0)
    }

    pub fn stats(&self) -> LinkStats {
        LinkStats {
            connections: self.inner.connections.load(Ordering::Relaxed),
            udp_forwarded: self.inner.udp_forwarded.load(Ordering::Relaxed),
            udp_dropped: self.inner.udp_dropped.load(Ordering::Relaxed),
        }
    }
}

impl Drop for FaultLink {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Release);
    }
}

/// When the sender's retransmissions of a segment first sent at `first_sent` next reach a
/// path that opened at `opened`.
pub(crate) fn next_retransmit(first_sent: Instant, opened: Instant) -> Instant {
    let mut wait = TCP_FIRST_RETRANSMIT;
    let mut at = first_sent + wait;
    while at < opened {
        wait *= 2;
        at += wait;
    }
    at
}

struct Due {
    at: Instant,
    order: u64,
    data: Vec<u8>,
}

impl PartialEq for Due {
    fn eq(&self, other: &Self) -> bool {
        (self.at, self.order) == (other.at, other.order)
    }
}
impl Eq for Due {}
impl PartialOrd for Due {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Due {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Earliest first out of a max-heap.
        (other.at, other.order).cmp(&(self.at, self.order))
    }
}

/// One direction of the datagram lane.
fn udp_lane(inner: Arc<Inner>, udp_a: Arc<Mutex<Arc<UdpSocket>>>, udp_b: Arc<UdpSocket>, a_to_b: bool) {
    let (queue_tx, queue_rx) = flume::unbounded::<Due>();
    // Late datagrams leave from their own thread, in the order they are due.
    {
        let (inner, udp_a, udp_b) = (inner.clone(), udp_a.clone(), udp_b.clone());
        std::thread::Builder::new()
            .name("seam-fault-udp-late".into())
            .spawn(move || {
                let mut heap = BinaryHeap::<Due>::new();
                while !inner.stop.load(Ordering::Acquire) {
                    while let Ok(due) = queue_rx.try_recv() {
                        heap.push(due);
                    }
                    let now = Instant::now();
                    while heap.peek().is_some_and(|d| d.at <= now) {
                        let due = heap.pop().unwrap();
                        send_udp(&inner, &udp_a, &udp_b, a_to_b, &due.data);
                    }
                    std::thread::sleep(Duration::from_micros(500));
                }
            })
            .expect("fault link thread");
    }
    let mut buf = [0u8; 2048];
    let mut order = 0u64;
    let mut face_gen = 0u64;
    let mut socket = if a_to_b { udp_a.lock().unwrap().clone() } else { udp_b.clone() };
    while !inner.stop.load(Ordering::Acquire) {
        if a_to_b {
            // B moved: A's datagrams to the old address go nowhere; listen at the new one.
            let (gen, face) = {
                let state = inner.state.lock().unwrap();
                (state.face_a_gen, state.face_a)
            };
            if gen != face_gen {
                face_gen = gen;
                socket = FaultLink::bind_face_a_udp(face, inner.b.port());
                *udp_a.lock().unwrap() = socket.clone();
            }
        }
        let Ok((len, src)) = socket.recv_from(&mut buf) else { continue };
        // Only the computer on this side.
        if v4(src) != v4(if a_to_b { inner.a } else { inner.b }) {
            continue;
        }
        let now = Instant::now();
        let (faults, radio) = {
            let state = inner.state.lock().unwrap();
            (state.faults.dir(a_to_b), state.faults.radio.clone())
        };
        if faults.udp_closed {
            inner.udp_dropped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        order += 1;
        let mut at = radio.map_or(now, |r| r.ready(now));
        if faults.udp_reorder && order % 2 == 1 {
            at += Duration::from_millis(3);
        }
        let copies = if faults.udp_dup { 2 } else { 1 };
        for _ in 0..copies {
            if at <= now {
                send_udp(&inner, &udp_a, &udp_b, a_to_b, &buf[..len]);
            } else {
                let _ = queue_tx.send(Due { at, order, data: buf[..len].to_vec() });
            }
        }
    }
}

fn send_udp(inner: &Inner, udp_a: &Mutex<Arc<UdpSocket>>, udp_b: &UdpSocket, a_to_b: bool, data: &[u8]) {
    // To B from the face that looks like A, and the other way round.
    let sent = if a_to_b {
        udp_b.send_to(data, inner.b)
    } else {
        udp_a.lock().unwrap().send_to(data, inner.a)
    };
    if sent.is_ok() {
        inner.udp_forwarded.fetch_add(1, Ordering::Relaxed);
    }
}

/// Accept connections at one face and relay each to the computer on the other side.
fn accept_loop(inner: Arc<Inner>, towards_a: bool) {
    let mut listener: Option<(u64, TcpListener)> = None;
    while !inner.stop.load(Ordering::Acquire) {
        let (blocked, face_a, face_gen) = {
            let state = inner.state.lock().unwrap();
            (state.faults.dials_blocked(), state.face_a, state.face_a_gen)
        };
        // A closed listener is an address nobody answers at.
        if blocked || listener.as_ref().is_some_and(|(gen, _)| *gen != face_gen) {
            listener = None;
        }
        if blocked {
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        if listener.is_none() {
            let at = if towards_a { (face_a, inner.b.port()) } else { (inner.face_b, inner.a.port()) };
            match TcpListener::bind(at) {
                Ok(l) => {
                    l.set_nonblocking(true).unwrap();
                    listener = Some((face_gen, l));
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
            }
        }
        let accepted = listener.as_ref().unwrap().1.accept();
        let Ok((near, _)) = accepted else {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        };
        // On to the other computer, from the face that looks like the caller.
        let (from, to) = if towards_a { (inner.face_b, inner.b) } else { (face_a, inner.a) };
        let Ok(far) = connect_from(from, to) else { continue };
        let _ = near.set_nonblocking(false);
        let _ = near.set_nodelay(true);
        let _ = far.set_nodelay(true);
        inner.connections.fetch_add(1, Ordering::Relaxed);
        let gen = inner.state.lock().unwrap().reset_gen;
        // `near` belongs to the caller: A when the call came in at the face towards A.
        relay(inner.clone(), near.try_clone().unwrap(), far.try_clone().unwrap(), towards_a, gen);
        relay(inner.clone(), far, near, !towards_a, gen);
    }
}

/// Connect to `to` from the address `ip`, any port.
fn connect_from(ip: Ipv4Addr, to: SocketAddr) -> std::io::Result<TcpStream> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None)?;
    socket.bind(&SocketAddr::new(IpAddr::V4(ip), 0).into())?;
    socket.connect_timeout(&to.into(), Duration::from_secs(2))?;
    Ok(socket.into())
}

/// Carry the bytes of one direction of one connection, as the link's state allows.
fn relay(inner: Arc<Inner>, mut from: TcpStream, mut to: TcpStream, a_to_b: bool, gen: u64) {
    let (tx, rx) = flume::unbounded::<(Instant, Vec<u8>)>();
    let stream = Arc::new(StreamLane::default());
    {
        let mut streams = inner.streams.lock().unwrap();
        streams.retain(|lane| !lane.over.load(Ordering::Acquire));
        streams.push(stream.clone());
    }
    let dead = Arc::new(AtomicBool::new(false));
    // Set by the writer when the far end is gone: the near end must hear of it too.
    let kill = Arc::new(AtomicBool::new(false));
    {
        let (inner, dead, kill) = (inner.clone(), dead.clone(), kill.clone());
        let from_reset = from.try_clone().unwrap();
        // Ends the connection when the link is reset or dropped, even while a read blocks.
        std::thread::Builder::new()
            .name("seam-fault-reset".into())
            .spawn(move || {
                while !dead.load(Ordering::Acquire) {
                    let over = inner.stop.load(Ordering::Acquire)
                        || kill.load(Ordering::Acquire)
                        || inner.state.lock().unwrap().reset_gen != gen;
                    if over {
                        dead.store(true, Ordering::Release);
                        let _ = from_reset.shutdown(Shutdown::Both);
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
            })
            .expect("fault link thread");
    }
    {
        let dead = dead.clone();
        let stream = stream.clone();
        std::thread::Builder::new()
            .name("seam-fault-read".into())
            .spawn(move || {
                let mut buf = vec![0u8; 16 * 1024];
                loop {
                    match from.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(len) => {
                            stream.waiting.fetch_add(1, Ordering::AcqRel);
                            if tx.send((Instant::now(), buf[..len].to_vec())).is_err() {
                                break;
                            }
                        }
                    }
                }
                dead.store(true, Ordering::Release);
            })
            .expect("fault link thread");
    }
    std::thread::Builder::new()
        .name("seam-fault-write".into())
        .spawn(move || {
            let lane = usize::from(!a_to_b);
            // Everything that waited behind a segment in retransmission leaves with it.
            let mut floor = Instant::now();
            // When the first segment of the current standstill was sent.
            let mut standstill: Option<Instant> = None;
            'conn: loop {
                let (at, data) = match rx.recv_timeout(Duration::from_millis(20)) {
                    Ok(chunk) => chunk,
                    Err(flume::RecvTimeoutError::Timeout) => {
                        if dead.load(Ordering::Acquire) && rx.is_empty() {
                            break;
                        }
                        continue;
                    }
                    Err(flume::RecvTimeoutError::Disconnected) => break,
                };
                let mut held = false;
                loop {
                    if inner.stop.load(Ordering::Acquire) {
                        break 'conn;
                    }
                    let (closed, opened, backoff, radio, reset) = {
                        let state = inner.state.lock().unwrap();
                        (
                            state.faults.dir(a_to_b).tcp_closed,
                            state.tcp_opened_at[lane],
                            state.faults.tcp_backoff,
                            state.faults.radio.clone(),
                            state.reset_gen != gen,
                        )
                    };
                    if reset {
                        break 'conn;
                    }
                    if closed {
                        held = true;
                        standstill.get_or_insert(at);
                        std::thread::sleep(Duration::from_millis(1));
                        continue;
                    }
                    let mut due = radio.map_or(at, |r| r.ready(at));
                    if held {
                        // A retransmission that meets a closed path again waits for the next.
                        let first = standstill.unwrap_or(at);
                        due = if backoff { next_retransmit(first, opened) } else { opened };
                        floor = floor.max(due);
                    } else if at > floor {
                        standstill = None;
                    }
                    let due = due.max(floor);
                    let left = due.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    std::thread::sleep(left.min(Duration::from_millis(1)));
                }
                let written = to.write_all(&data);
                stream.waiting.fetch_sub(1, Ordering::AcqRel);
                if written.is_err() {
                    kill.store(true, Ordering::Release);
                    break;
                }
            }
            stream.over.store(true, Ordering::Release);
            let _ = to.shutdown(Shutdown::Both);
        })
        .expect("fault link thread");
}

/// The stress test asks "is a key left held" only once nothing is on its way: a release that
/// was sent into a stream that stood still arrives with the sender's next retransmission, long
/// after the path is open again.
#[test]
#[cfg_attr(not(windows), ignore = "the relay needs every 127.x.y.z address, which only Windows gives")]
fn a_stream_that_stood_still_is_in_flight_until_the_retransmission() {
    let ips = [Ipv4Addr::new(127, 78, 250, 1), Ipv4Addr::new(127, 78, 250, 2)];
    let ports = super::ports::relay_ports(&ips, &[(0, 1, 250)]);
    let a = SocketAddr::from((ips[0], ports[0]));
    let b = SocketAddr::from((ips[1], ports[1]));
    let listener_b = TcpListener::bind(b).unwrap();
    let link = FaultLink::start(a, b, 250);
    let mut from_a = TcpStream::connect(link.toward_a()).unwrap();
    let (mut at_b, _) = listener_b.accept().unwrap();
    at_b.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut buf = [0u8; 16];
    let settled = |link: &FaultLink| {
        let until = Instant::now() + Duration::from_secs(5);
        while link.stream_in_flight() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(1));
        }
        !link.stream_in_flight()
    };

    // An open stream holds nothing once the bytes are through.
    from_a.write_all(b"one").unwrap();
    assert_eq!(at_b.read(&mut buf).unwrap(), 3);
    assert!(settled(&link), "nothing is on its way on an open stream");

    // The stream stands still: what A sends now waits in the relay.
    link.set(|f| f.a_to_b.tcp_closed = true);
    let sent = Instant::now();
    from_a.write_all(b"two").unwrap();
    std::thread::sleep(Duration::from_millis(400));
    assert!(link.stream_in_flight(), "held while the stream stands still");

    // Open again after 0.4 s: A's retransmission at 0.3 s met the closed path, the next one is
    // due 0.9 s after the first sending. Until then the bytes are still on their way.
    link.set(|f| f.a_to_b.tcp_closed = false);
    std::thread::sleep(Duration::from_millis(100));
    assert!(link.stream_in_flight(), "open again, but the retransmission has not come yet");
    assert_eq!(at_b.read(&mut buf).unwrap(), 3);
    let took = sent.elapsed();
    assert!(took >= Duration::from_millis(880), "arrived with the second retransmission, after {took:?}");
    assert!(settled(&link), "nothing is on its way after the retransmission");

    // A connection that ends takes what it still held with it.
    link.set(|f| f.a_to_b.tcp_closed = true);
    from_a.write_all(b"three").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(link.stream_in_flight());
    link.reset();
    assert!(settled(&link), "what a reset connection held is lost, not on its way");
}
