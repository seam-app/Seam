//! The connection matrix: real engines with the product's timing, a network between them that
//! misbehaves in a scripted way (`fault_link.rs`), and a scripted user who keeps moving the
//! pointer, typing and clicking through it. After every fault the same things are checked:
//!
//! (a) the computers are connected again within a stated time;
//! (b) no key or button is doubled, reordered or left held, and none is lost while the link holds;
//! (c) the hand always moves a cursor the user can see, and the emergency hotkey frees it;
//! (d) every computer names the same focus host;
//! (e) the link is not rebuilt more often than the fault explains, and nothing piles up;
//! (f) "Stay here" is on only for the computer the cursor is on, ends by itself when the cursor
//!     leaves it for any reason, and can always be turned off;
//! (j) a jump key takes the cursor where it says or is refused with a message, and is not kept
//!     for later.
//!
//! The time in (c) is the hand's own ([`HandClock`]): what the scripted user spent waiting
//! for a processor is not time in which the hand moved. Scenarios run side by side, as many
//! as the machine has processors for ([`at_once`]).
//!
//! Everything runs on loopback in real time with mock devices. It is a simulation: the relay's
//! faults are a model (see `fault_link.rs`), no clock jumps, and no operating system changes an
//! address. Numbers are printed per scenario.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use super::fault_link::{FaultLink, Faults, Radio};
use super::*;
use crate::mock::{MockHandle, OsPointerModel};
use seam_platform::InputBlock;

const W: f64 = 1440.0;
const H: f64 = 900.0;
const LEFT: u16 = 0x1000;
/// Input this old is no longer what the user means: the pointer has moved on since.
const STALE_MS: f64 = 5_000.0;
/// A key that repeats may stay down on the other computer this much longer than under the
/// hand: the one second after which a silent stream lets go of it, a ping interval to notice,
/// and room for a loaded machine.
const OVERHELD_LIMIT_MS: u64 = 1_500;
/// The modifiers of the scripted user's jump hotkeys (not the Shift the hand holds while it
/// types), and the mask key Seam presses with them on a Windows computer.
const JUMP_MODS: [u16; 3] = [hid::KEY_RIGHT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_RIGHT_SHIFT];
const JUMP_EXTRA: [u16; 4] = [hid::KEY_RIGHT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_RIGHT_SHIFT, hid::KEY_F24];

static NEXT_NET: AtomicU8 = AtomicU8::new(0);

fn next_net() -> u8 {
    NEXT_NET.fetch_add(1, Ordering::Relaxed) % 250 + 1
}

fn free_port(ip: Ipv4Addr) -> u16 {
    std::net::TcpListener::bind((ip, 0)).unwrap().local_addr().unwrap().port()
}

fn pace(at: Instant) {
    loop {
        let left = at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return;
        }
        std::thread::sleep(left.min(Duration::from_millis(1)));
    }
}

struct Host {
    id: Uuid,
    mock: MockHandle,
    engine: Engine,
    dir: PathBuf,
}

/// Two or three computers in a row, left to right, every pair joined through its own relay.
/// The first is the Space owner and has the highest id, so that every link is dialled by the
/// computer with the lower id, as discovery does it in the product.
struct Rig {
    hosts: Vec<Host>,
    /// `(a, b, link)`: `link` was started with computer `a` as its A side.
    links: Vec<(usize, usize, FaultLink)>,
    /// Where a computer that moved can be reached now, per link.
    moved: Mutex<HashMap<(usize, usize), SocketAddr>>,
}

impl Rig {
    /// With `flip` the dialling computer is the A side of each relay, so that
    /// [`FaultLink::move_b`] moves the computer that is being dialled.
    fn start(n: usize, flip: bool, udp_blocked: bool) -> Self {
        // Every computer of every rig has a loopback address of its own, so that rigs running
        // side by side can never be handed the same port and end up in each other's Space.
        let own = next_net();
        let ips: Vec<Ipv4Addr> = (0..n).map(|i| Ipv4Addr::new(127, 78, own, i as u8 + 1)).collect();
        let ports: Vec<u16> = ips.iter().map(|ip| free_port(*ip)).collect();
        let addr = |i: usize| SocketAddr::new(IpAddr::V4(ips[i]), ports[i]);
        let mut links = Vec::new();
        for lo in 0..n {
            for hi in lo + 1..n {
                let (a, b) = if flip { (hi, lo) } else { (lo, hi) };
                links.push((a, b, FaultLink::start(addr(a), addr(b), next_net())));
            }
        }
        let hosts: Vec<Host> = (0..n)
            .map(|i| {
                let id = Uuid::from_u128(9_100 + (n - i) as u128);
                let dir = temp_config_dir(&format!("matrix-{i}"));
                let (mock, backend) =
                    MockPlatform::with_os(Os::Windows, vec![display(i as u32 + 1, 1440, 900)]);
                mock.set_os_pointer_model(OsPointerModel::Windows { stale_sample: false });
                let mut opts = loopback_start_opts(id, &format!("Matrix{i}"));
                // The product's own timing: this suite is about those numbers.
                opts.bind_addr = Some(addr(i));
                opts.ping_interval = seam_net::DEFAULT_PING_INTERVAL;
                opts.peer_timeout = seam_net::DEFAULT_PEER_TIMEOUT;
                let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
                Host { id, mock, engine, dir }
            })
            .collect();
        let rig = Self { hosts, links, moved: Mutex::new(HashMap::new()) };
        let transport = if udp_blocked { "tcp-fallback" } else { "udp" };
        for (_, _, link) in &rig.links {
            link.set(|f| (f.a_to_b.udp_closed, f.b_to_a.udp_closed) = (udp_blocked, udp_blocked));
        }


        let code = rig.hosts[0].engine.create_space("Matrix", None).unwrap();
        assert_eq!(rig.hosts[0].engine.listen_addr(), Some(addr(0)));
        for i in 1..n {
            rig.hosts[i].engine.join_space_at(&code, None, &[rig.reach(i, 0)]).unwrap();
        }
        // The lower id dials: the later computer of each remaining pair.
        for lo in 1..n {
            for hi in lo + 1..n {
                rig.hosts[hi].engine.connect_manual(&rig.reach(hi, lo).to_string()).unwrap();
            }
        }
        assert!(
            wait_until(Duration::from_secs(15), || rig.connected(transport)),
            "the matrix computers did not find each other"
        );
        // As in the product, every peer is also known from discovery, at the address already
        // in use: the dialling computer of each pair has two diallers for it.
        for lo in 0..n {
            for hi in lo + 1..n {
                rig.hosts[hi].engine.test_discover_peer(rig.hosts[lo].id, vec![rig.reach(hi, lo)]);
            }
        }
        let version = rig.hosts[0].engine.snapshot().layout.version + 10;
        let placements: Vec<Placement> = rig
            .hosts
            .iter()
            .enumerate()
            .map(|(i, h)| Placement {
                host: h.id,
                display_id: i as u32 + 1,
                gx: i as i32 * 1440,
                gy: 0,
                w: 1440,
                h: 900,
            })
            .collect();
        assert!(
            wait_until(Duration::from_secs(5), || rig.hosts[0]
                .engine
                .set_layout(Layout::new(version, rig.hosts[0].id, placements.clone()))
                .is_ok()),
            "the matrix layout was refused"
        );
        assert!(wait_until(Duration::from_secs(5), || rig
            .hosts
            .iter()
            .all(|h| h.engine.snapshot().layout.version > version)));
        rig
    }

    fn link(&self, i: usize, j: usize) -> (&FaultLink, bool) {
        self.links
            .iter()
            .find_map(|(a, b, link)| {
                ((*a, *b) == (i, j)).then_some((link, true)).or(((*a, *b) == (j, i)).then_some((link, false)))
            })
            .expect("a link between the two computers")
    }

    /// The address at which computer `from` reaches computer `to`.
    fn reach(&self, from: usize, to: usize) -> SocketAddr {
        let (link, from_is_a) = self.link(from, to);
        if from_is_a {
            link.toward_a()
        } else {
            link.toward_b()
        }
    }

    /// Change the faults of the link between `i` and `j`. In the closure "a to b" means from
    /// the lower index to the higher, however the relay was built.
    fn faults(&self, i: usize, j: usize, change: &(dyn Fn(&mut Faults) + Send + Sync)) {
        let (lo, hi) = (i.min(j), i.max(j));
        let (link, lo_is_a) = self.link(lo, hi);
        link.set(|faults| {
            if !lo_is_a {
                std::mem::swap(&mut faults.a_to_b, &mut faults.b_to_a);
            }
            change(faults);
            if !lo_is_a {
                std::mem::swap(&mut faults.a_to_b, &mut faults.b_to_a);
            }
        });
    }

    /// Every computer sees every other one online, with motion on `transport`.
    fn connected(&self, transport: &str) -> bool {
        let others = self.hosts.len() - 1;
        self.hosts.iter().all(|h| {
            let snap = h.engine.snapshot();
            snap.peers
                .iter()
                .filter(|p| p.online && p.link.as_ref().is_some_and(|l| l.transport == transport))
                .count()
                == others
        })
    }

    /// The computers that show a cursor of their own.
    fn free(&self) -> Vec<usize> {
        (0..self.hosts.len()).filter(|i| !self.hosts[*i].mock.is_grabbed()).collect()
    }

    /// Bring the cursor to the middle of computer `host` with the devices of `driver`.
    fn go_to(&self, driver: usize, host: usize) -> Result<(), String> {
        let mock = &self.hosts[driver].mock;
        let glide = |dx: f64, dy: f64| {
            let steps = (dx.abs().max(dy.abs()) / 60.0).ceil().max(1.0) as usize;
            for _ in 0..steps {
                mock.hid(dx / steps as f64, dy / steps as f64);
                pace(Instant::now() + Duration::from_millis(2));
            }
        };
        for _ in 0..12 {
            std::thread::sleep(Duration::from_millis(250));
            // While the cursor is handed over no computer shows it, or two do. On a busy
            // machine that moment can be long; a picture that stays wrong is the failure.
            wait_until(Duration::from_secs(2), || self.free().len() == 1);
            let [at] = self.free()[..] else {
                return Err(format!("computers showing a cursor: {:?}", self.free()));
            };
            let (_, cx, cy) = self.hosts[at].mock.cursor_pos();
            let dy = H / 2.0 - cy;
            if at == host && (W / 2.0 - cx).abs() < 0.01 && dy.abs() < 0.01 {
                return Ok(());
            }
            if dy != 0.0 {
                glide(0.0, dy);
            }
            if at == host {
                glide(W / 2.0 - cx, 0.0);
            } else if host > at {
                glide(W - 1.0 - cx + 120.0, 0.0);
            } else {
                glide(-cx - 120.0, 0.0);
            }
        }
        Err(format!("could not bring the cursor to computer {host}"))
    }

    fn stop(self) {
        for host in &self.hosts {
            host.engine.shutdown();
        }
        for host in &self.hosts {
            let _ = std::fs::remove_dir_all(&host.dir);
        }
    }
}

/// A key or button edge the scripted user produced.
#[derive(Debug, Clone, Copy)]
struct Sent {
    at: Instant,
    kind: u16,
    down: bool,
    /// The engine took it to send on; otherwise it stayed on the user's own computer.
    taken: bool,
}

/// The keys the scripted user types, in turn: letters, digits, punctuation, function keys
/// and the keypad, 76 of them, so that at a key every 160 ms none comes round again for twelve
/// seconds and a late key cannot be taken for a later press of the same one.
fn typed_key(n: usize) -> u16 {
    const RANGES: [(u16, u16); 4] = [(0x04, 0x27), (0x2D, 0x38), (0x3A, 0x45), (0x54, 0x63)];
    let mut n = (n % 76) as u16;
    for (first, last) in RANGES {
        let len = last - first + 1;
        if n < len {
            return first + n;
        }
        n -= len;
    }
    unreachable!("76 keys in four ranges")
}

#[derive(Default)]
struct HandLog {
    sent: Vec<Sent>,
}

/// Between two reports the scripted hand waits 8 ms. More than this, and it was not waiting:
/// its thread had no processor. Two intervals, because a timer may tick only every 15.6 ms.
const HAND_WAIT_MAX: Duration = Duration::from_millis(16);

struct HandTime {
    counted: Duration,
    since: Instant,
    reporting: bool,
}

impl HandTime {
    fn at(&self, now: Instant) -> Duration {
        let open = now.saturating_duration_since(self.since);
        self.counted + if self.reporting { open } else { open.min(HAND_WAIT_MAX) }
    }

    fn turn(&mut self, now: Instant, reporting: bool) {
        *self = Self { counted: self.at(now), since: now, reporting }
    }
}

/// The time in which the scripted hand was moving, for check (c).
///
/// The hand is a thread like any other in this test. When the machine gives it no processor
/// for half a second, it reports nothing for half a second, and no cursor moves: by the wall
/// clock that looks like a freeze of the product, and it is the user's hand that stood still.
/// So this clock runs as the hand does. Everything the hand spends inside a report, a key or
/// a click counts in full, however long: there it is in the engine, and an engine that holds
/// the hand up is exactly what (c) is about. The wait between two reports counts as far as
/// [`HAND_WAIT_MAX`]. On a machine that is not short of processors this is the wall clock.
struct HandClock(Mutex<HandTime>);

impl HandClock {
    fn start() -> Arc<Self> {
        Arc::new(Self(Mutex::new(HandTime { counted: Duration::ZERO, since: Instant::now(), reporting: false })))
    }

    fn now(&self) -> Duration {
        self.0.lock().unwrap().at(Instant::now())
    }

    /// The hand starts (`true`) or ends a report with the keys and clicks that go with it.
    fn reporting(&self, on: bool) {
        self.0.lock().unwrap().turn(Instant::now(), on);
    }
}

/// The scripted user at one computer: the pointer in circles of 30 units at 125 Hz, a letter
/// every 160 ms, Shift held for 0.8 s of every 2.4 s, a click every 1.1 s.
struct Hand {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<HandLog>,
}

impl Hand {
    fn start(mock: MockHandle, clock: Arc<HandClock>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut log = HandLog::default();
            let edge = |log: &mut HandLog, kind: u16, down: bool| {
                let event = if kind == LEFT {
                    CapturedEvent::Button { button: Button::Left, down }
                } else {
                    CapturedEvent::Key { usage: kind, down }
                };
                let at = Instant::now();
                let taken = mock.emit(event);
                log.sent.push(Sent { at, kind, down, taken });
            };
            let point = |k: u64| {
                let angle = std::f64::consts::TAU * (k % 100) as f64 / 100.0;
                (30.0 * angle.cos(), 30.0 * angle.sin())
            };
            let start = Instant::now();
            let mut letter = 0usize;
            let mut tick = 0u64;
            loop {
                // Stop only at the end of a circle with everything released.
                if stop_c.load(Ordering::Acquire) && tick.is_multiple_of(300) {
                    break;
                }
                pace(start + Duration::from_millis(8 * tick));
                clock.reporting(true);
                let (from, to) = (point(tick), point(tick + 1));
                mock.hid(to.0 - from.0, to.1 - from.1);
                match tick % 20 {
                    0 => edge(&mut log, typed_key(letter), true),
                    6 => {
                        edge(&mut log, typed_key(letter), false);
                        letter += 1;
                    }
                    _ => {}
                }
                match tick % 300 {
                    100 => edge(&mut log, hid::KEY_LEFT_SHIFT, true),
                    200 => edge(&mut log, hid::KEY_LEFT_SHIFT, false),
                    _ => {}
                }
                match tick % 140 {
                    70 => edge(&mut log, LEFT, true),
                    75 => edge(&mut log, LEFT, false),
                    _ => {}
                }
                clock.reporting(false);
                tick += 1;
            }
            log
        });
        Self { stop, thread }
    }

    fn finish(self) -> HandLog {
        self.stop.store(true, Ordering::Release);
        self.thread.join().expect("hand thread")
    }
}

#[derive(Default)]
struct WatchLog {
    /// Longest time in which the hand moved and no cursor anywhere did, by the hand's clock.
    worst_freeze: Duration,
    /// The same by the wall clock, which also counts the time the hand had no processor.
    worst_freeze_wall: Duration,
    /// `(when, observer, peer, online, transport)` at every change.
    links: Vec<(Instant, usize, usize, bool, String)>,
    /// Longest time the user's computer was grabbed while it saw the focus host offline.
    trapped: Duration,
}

struct Watch {
    stop: Arc<AtomicBool>,
    /// Set when the hand stops: a still cursor is no longer a frozen one.
    hand_done: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<WatchLog>,
}

impl Watch {
    fn start(rig: &Arc<Rig>, driver: usize, clock: Arc<HandClock>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let hand_done = Arc::new(AtomicBool::new(false));
        let (stop_c, hand_done_c, rig) = (stop.clone(), hand_done.clone(), rig.clone());
        let thread = std::thread::spawn(move || {
            let mut log = WatchLog::default();
            let ids: Vec<Uuid> = rig.hosts.iter().map(|h| h.id).collect();
            let cursors = || rig.hosts.iter().map(|h| h.mock.cursor_pos()).collect::<Vec<_>>();
            let mut last = cursors();
            let mut moved_at = (Instant::now(), clock.now());
            let mut seen: HashMap<(usize, usize), (bool, String)> = HashMap::new();
            let mut trapped_since: Option<Instant> = None;
            let mut round = 0u64;
            while !stop_c.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(2));
                let now = Instant::now();
                let at = cursors();
                let hand_now = clock.now();
                if at != last {
                    last = at;
                    moved_at = (now, hand_now);
                }
                if !hand_done_c.load(Ordering::Acquire) {
                    log.worst_freeze = log.worst_freeze.max(hand_now.saturating_sub(moved_at.1));
                    log.worst_freeze_wall = log.worst_freeze_wall.max(now - moved_at.0);
                }
                round += 1;
                if !round.is_multiple_of(8) {
                    continue;
                }
                for (i, host) in rig.hosts.iter().enumerate() {
                    let snap = host.engine.snapshot();
                    for peer in &snap.peers {
                        let Some(j) = ids.iter().position(|id| *id == peer.id) else { continue };
                        let transport =
                            peer.link.as_ref().map(|l| l.transport.clone()).unwrap_or_default();
                        let state = (peer.online, transport);
                        if seen.get(&(i, j)) != Some(&state) {
                            log.links.push((now, i, j, state.0, state.1.clone()));
                            seen.insert((i, j), state);
                        }
                    }
                    if i == driver {
                        let focus_offline = snap.active_host != host.id
                            && snap.peers.iter().any(|p| p.id == snap.active_host && !p.online);
                        if focus_offline && host.mock.is_grabbed() {
                            let since = *trapped_since.get_or_insert(now);
                            log.trapped = log.trapped.max(now - since);
                        } else {
                            trapped_since = None;
                        }
                    }
                }
            }
            log
        });
        Self { stop, hand_done, thread }
    }

    fn finish(self) -> WatchLog {
        self.stop.store(true, Ordering::Release);
        self.thread.join().expect("watch thread")
    }
}

type Change = Box<dyn Fn(&mut Faults) + Send + Sync>;

enum Step {
    /// Change the faults of the link between two computers.
    Link(usize, usize, Change),
    /// Close every connection of that link at both ends.
    Reset(usize, usize),
    /// The computer that is dialled on that link gets another address (the rig must be flipped),
    /// or the dialling one does (not flipped).
    Move(usize, usize),
    /// The dialling computer of that link hears the moved computer's new address.
    Discover(usize, usize),
    /// Discovery announces the peer again at the address it has, as a computer does when its
    /// network comes back.
    Announce(usize, usize),
    /// A computer goes to sleep or wakes.
    Asleep(usize, bool),
    /// The user presses the emergency hotkey and must be free at once.
    Emergency,
    /// The user presses the jump hotkey for that computer, and the cursor must go there.
    Jump(usize),
    /// The same, for a computer that cannot take the cursor: nothing moves, a message is shown.
    JumpRefused(usize),
    /// The user turns "Stay here" on or off from their own computer, for the computer the
    /// cursor is on.
    Stay(bool),
}

struct Scenario {
    name: &'static str,
    hosts: usize,
    flip: bool,
    /// Whose mouse and keyboard the user holds, and where the cursor is when the fault starts.
    driver: usize,
    target: usize,
    steps: Vec<(u64, Step)>,
    /// When the fault starts and when the network is whole again, in ms of the run.
    fault: (u64, u64),
    /// How long the user keeps working.
    run_ms: u64,
    /// The link must hold: no key may be lost and the cursor must end where the hand left it.
    holds: bool,
    /// A link may drop even though the user's own link must hold.
    drops_ok: bool,
    /// No datagram gets through from before the computers first meet.
    udp_blocked: bool,
    /// Motion transport every link must end on.
    transport: &'static str,
    /// The computers must be connected again this long after the network is whole.
    recover_ms: u64,
    /// The hand may move nothing for at most this long.
    freeze_ms: u64,
    /// Failures of this round that are written down and not yet fixed. They are printed, and the
    /// scenario fails if one of them stops happening without being removed here.
    known: &'static [&'static str],
    /// The same, for a failure that depends on timing and does not happen in every run.
    sometimes: &'static [&'static str],
    /// The scenario pins the cursor: whether the pin must still be on at the end (`true`), or
    /// must have ended by itself (`false`).
    pin_survives: Option<bool>,
    /// Where the cursor must be at the end, when jumps or a pin moved it from `target`.
    ends_on: Option<usize>,
}

#[derive(Debug, Default, Clone)]
struct Outcome {
    name: &'static str,
    /// From the start of the fault until the first and the last computer saw a link drop.
    detect_ms: Option<(u64, u64)>,
    /// From the end of the fault until every link was up, and until all were on the transport.
    online_ms: Option<u64>,
    settled_ms: Option<u64>,
    drops: usize,
    connections: u64,
    freeze_ms: u64,
    trapped_ms: u64,
    keys_taken: usize,
    keys_lost: usize,
    /// Presses that arrived more than [`STALE_MS`] after the hand made them.
    stale: usize,
    /// How much longer than under the hand a letter stayed down on the other computer, at
    /// worst: past about half a second the operating system there starts repeating it.
    overheld_ms: u64,
    key_delay_ms: (f64, f64, f64),
    failures: Vec<String>,
    /// What happened and when, in ms of the run; printed with `SEAM_MATRIX_TRACE=1`.
    trace: Vec<String>,
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn run(scn: &Scenario) -> Outcome {
    let mut out = Outcome { name: scn.name, ..Outcome::default() };
    let rig = Arc::new(Rig::start(scn.hosts, scn.flip, scn.udp_blocked));
    let driver = &rig.hosts[scn.driver];
    if let Err(err) = rig.go_to(scn.driver, scn.target) {
        out.failures.push(format!("setup: {err}"));
        return out;
    }
    std::thread::sleep(Duration::from_millis(300));
    let before: Vec<usize> = rig.hosts.iter().map(|h| h.mock.injected().len()).collect();
    let cursor_before = rig.hosts[scn.target].mock.cursor_pos();
    let connections_before: u64 = rig.links.iter().map(|l| l.2.stats().connections).sum();

    let clock = HandClock::start();
    let watch = Watch::start(&rig, scn.driver, clock.clone());
    let hand = Hand::start(driver.mock.clone(), clock);
    let start = Instant::now();
    let at = |ms: u64| start + Duration::from_millis(ms);
    let mut emergency_failed = None;
    let mut cues = driver.engine.subscribe();
    let mut hotkey_failures: Vec<String> = Vec::new();
    // Ctrl+Alt+Shift and the number of that computer, on the user's own keyboard. Returns
    // whether Seam took the key.
    let press_jump = |target: usize| {
        let order = driver.engine.snapshot().jump_order;
        let Some(slot) = order.iter().position(|id| *id == rig.hosts[target].id) else {
            return false;
        };
        for usage in JUMP_MODS {
            driver.mock.emit(CapturedEvent::Key { usage, down: true });
        }
        let key = hid::KEY_1 + slot as u16;
        let taken = driver.mock.emit(CapturedEvent::Key { usage: key, down: true });
        driver.mock.emit(CapturedEvent::Key { usage: key, down: false });
        for usage in JUMP_MODS {
            driver.mock.emit(CapturedEvent::Key { usage, down: false });
        }
        taken
    };
    for (ms, step) in &scn.steps {
        pace(at(*ms));
        match step {
            Step::Link(i, j, change) => rig.faults(*i, *j, change.as_ref()),
            Step::Reset(i, j) => rig.link(*i, *j).0.reset(),
            Step::Move(i, j) => {
                let (lo, hi) = (*i.min(j), *i.max(j));
                let addr = rig.link(lo, hi).0.move_b();
                rig.moved.lock().unwrap().insert((lo, hi), addr);
            }
            Step::Discover(i, j) => {
                let (lo, hi) = (*i.min(j), *i.max(j));
                let addr = rig.moved.lock().unwrap()[&(lo, hi)];
                // The moved computer is the B side of the relay.
                let (a, b) = rig.links.iter().find(|l| (l.0.min(l.1), l.0.max(l.1)) == (lo, hi)).map(|l| (l.0, l.1)).unwrap();
                rig.hosts[a].engine.test_discover_peer(rig.hosts[b].id, vec![addr]);
            }
            Step::Announce(i, j) => {
                let (lo, hi) = (*i.min(j), *i.max(j));
                rig.hosts[hi].engine.test_discover_peer(rig.hosts[lo].id, vec![rig.reach(hi, lo)]);
            }
            Step::Asleep(i, asleep) => rig.hosts[*i].mock.block_input(InputBlock::System, *asleep),
            Step::Emergency => {
                driver.mock.emit(CapturedEvent::EmergencyRelease);
                if !driver.mock.wait_for_grab(false, Duration::from_millis(100)) {
                    emergency_failed = Some("the emergency hotkey did not free the user's computer within 100 ms");
                }
            }
            Step::Jump(target) => {
                // The hand clicks now and then, and a jump in the middle of a click is refused
                // by design: the user presses again.
                let there = || driver.engine.snapshot().active_host == rig.hosts[*target].id;
                let mut done = false;
                for _ in 0..8 {
                    if !press_jump(*target) {
                        hotkey_failures.push(format!("(j) the jump key for computer {target} was typed instead of taken"));
                        break;
                    }
                    if wait_until(Duration::from_millis(400), there) {
                        done = true;
                        break;
                    }
                }
                if !done {
                    hotkey_failures.push(format!("(j) the jump to computer {target} did not happen"));
                }
            }
            Step::JumpRefused(target) => {
                while cues.try_recv().is_ok() {}
                let before = driver.engine.snapshot().active_host;
                press_jump(*target);
                let told = wait_until(Duration::from_millis(500), || {
                    matches!(cues.try_recv(), Ok(EngineEvent::Cue { code, .. }) if code.starts_with("jump:"))
                });
                if !told {
                    hotkey_failures.push(format!("(j) no message for the jump to computer {target} that cannot be made"));
                }
                if driver.engine.snapshot().active_host != before {
                    hotkey_failures.push(format!("(j) the jump to computer {target} moved the cursor although it had to be refused"));
                }
            }
            Step::Stay(on) => {
                if let Err(code) = driver.engine.set_stay(*on) {
                    hotkey_failures.push(format!("(f) \"Stay here\" {on} was refused: {code}"));
                }
            }
        }
    }
    pace(at(scn.run_ms));
    let hand_log = hand.finish();
    watch.hand_done.store(true, Ordering::Release);
    let fault_end = at(scn.fault.1);

    // (a) Connected again, on the expected transport.
    let deadline = fault_end.max(Instant::now()) + Duration::from_secs(20);
    let mut settled = false;
    while Instant::now() < deadline {
        if rig.connected(scn.transport) {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(600));
    let watch_log = watch.finish();
    if !settled {
        out.failures.push(format!("(a) not connected on {} within 20 s of the fault's end", scn.transport));
    }
    let fault_start = at(scn.fault.0);
    let drops: Vec<Instant> = watch_log
        .links
        .iter()
        .filter(|l| !l.3 && l.0 >= fault_start)
        .map(|l| l.0)
        .collect();
    out.drops = drops.len();
    let ms = |t: Instant| t.saturating_duration_since(start).as_millis();
    for (when, i, j, online, transport) in &watch_log.links {
        out.trace.push(format!("{:>6} link {i}->{j} online={online} {transport}", ms(*when)));
    }
    let mut was_taken = None;
    for sent in &hand_log.sent {
        if was_taken != Some(sent.taken) {
            out.trace.push(format!("{:>6} hand: keys {}", ms(sent.at), if sent.taken { "taken" } else { "stay local" }));
            was_taken = Some(sent.taken);
        }
    }
    if let (Some(first), Some(last)) = (drops.iter().min(), drops.iter().max()) {
        out.detect_ms = Some(((*first - fault_start).as_millis() as u64, (*last - fault_start).as_millis() as u64));
    }
    // The last moment a link was seen down or off its transport.
    let mut state: HashMap<(usize, usize), (bool, String)> = HashMap::new();
    let (mut online_at, mut settled_at) = (None, None);
    for (when, i, j, online, transport) in &watch_log.links {
        state.insert((*i, *j), (*online, transport.clone()));
        let all = |f: &dyn Fn(&(bool, String)) -> bool| state.values().all(f);
        if all(&|s| s.0) {
            online_at.get_or_insert(*when);
        } else {
            online_at = None;
        }
        if all(&|s| s.0 && s.1 == scn.transport) {
            settled_at.get_or_insert(*when);
        } else {
            settled_at = None;
        }
    }
    let after = |t: Option<Instant>| t.map(|t| t.saturating_duration_since(fault_end).as_millis() as u64);
    out.online_ms = after(online_at);
    out.settled_ms = after(settled_at);
    out.connections = rig.links.iter().map(|l| l.2.stats().connections).sum::<u64>() - connections_before;
    out.freeze_ms = watch_log.worst_freeze.as_millis() as u64;
    out.trapped_ms = watch_log.trapped.as_millis() as u64;
    if settled && out.settled_ms.is_some_and(|ms| ms > scn.recover_ms) {
        out.failures.push(format!("(a) connected {} ms after the fault's end, limit {}", out.settled_ms.unwrap(), scn.recover_ms));
    }
    if out.freeze_ms > scn.freeze_ms {
        out.failures.push(format!(
            "(c) the hand moved nothing for {} ms, limit {} ({} ms by the wall clock)",
            out.freeze_ms,
            scn.freeze_ms,
            watch_log.worst_freeze_wall.as_millis()
        ));
    }
    if out.trapped_ms > 400 {
        out.failures.push(format!("(c) grabbed for {} ms while the focus host was offline", out.trapped_ms));
    }
    if let Some(failed) = emergency_failed {
        out.failures.push(format!("(c) {failed}"));
    }
    out.failures.append(&mut hotkey_failures);
    // Every drop is seen by two computers and needs one new connection.
    if out.connections * 2 > out.drops.max(2) as u64 {
        out.failures.push(format!(
            "(e) {} connections were made for {} drops: a reconnect storm",
            out.connections, out.drops
        ));
    }
    if scn.holds && !scn.drops_ok && out.drops > 0 {
        out.failures.push(format!("(a) a link dropped {} times in a fault it should ride out", out.drops));
    }

    // (b) Keys and buttons: what the engine took against what the other computers got.
    let mut got: Vec<(Instant, usize, u16, bool)> = Vec::new();
    for (i, host) in rig.hosts.iter().enumerate() {
        for (when, event) in host.mock.injected_since(before[i]) {
            match event {
                InjectedEvent::Key { usage, down } => got.push((when, i, usage, down)),
                InjectedEvent::Button { button: Button::Left, down } => got.push((when, i, LEFT, down)),
                _ => {}
            }
        }
    }
    got.sort_by_key(|g| g.0);
    // The modifiers of a jump hotkey are not the hand's typing: they are only checked for
    // being released wherever they went down.
    let mut jump_keys: HashMap<(usize, u16), i32> = HashMap::new();
    got.retain(|(_, host, kind, down)| {
        let extra = JUMP_EXTRA.contains(kind);
        if extra {
            *jump_keys.entry((*host, *kind)).or_default() += if *down { 1 } else { -1 };
        }
        !extra
    });
    for ((host, kind), balance) in jump_keys {
        // On the user's own computer the presses came from the keyboard itself, and Seam
        // injects only the releases.
        if balance > 0 || (balance < 0 && host != scn.driver) {
            out.failures.push(format!("(j) the hotkey key {kind:#x} is left wrong on computer {host}: {balance}"));
        }
    }
    for (when, host, kind, down) in &got {
        out.trace.push(format!("{:>6} computer {host} got {kind:#x} {}", ms(*when), if *down { "down" } else { "up" }));
    }
    for sent in hand_log.sent.iter().filter(|s| s.taken) {
        out.trace.push(format!("{:>6} hand sent {:#x} {}", ms(sent.at), sent.kind, if sent.down { "down" } else { "up" }));
    }
    let taken: Vec<Sent> = hand_log.sent.iter().copied().filter(|s| s.taken).collect();
    out.keys_taken = taken.iter().filter(|s| s.down).count();
    // The stream keeps order, so a press that arrives is the first press of that key the hand
    // made after the last one that arrived; the presses skipped on the way are lost. A release
    // belongs to the press it ends, whether the hand or the engine made it.
    let mut floor = 0usize;
    let mut held: HashMap<(usize, u16), (usize, Instant)> = HashMap::new();
    let mut delays = Vec::new();
    let mut arrived = 0usize;
    for (when, host, kind, down) in got.iter().filter(|g| g.1 != scn.driver) {
        let late = |sent: &Sent| when.saturating_duration_since(sent.at).as_secs_f64() * 1e3;
        if *down {
            if held.contains_key(&(*host, *kind)) {
                out.failures.push(format!("(b) {kind:#x} went down twice on computer {host}"));
            }
            // A typed key comes round again only after twelve seconds, so the press that
            // arrived is the last one of that key the hand made. Shift and the button repeat
            // too often for that; for them it is the first one not yet accounted for.
            let typed = *kind != LEFT && *kind != hid::KEY_LEFT_SHIFT;
            let mut presses = taken.iter().enumerate().skip(floor).filter(|(_, s)| s.down && s.kind == *kind);
            let found = if typed {
                presses.take_while(|(_, s)| s.at <= *when).last()
            } else {
                presses.next()
            };
            match found {
                Some((index, press)) => {
                    arrived += 1;
                    if typed {
                        delays.push(late(press));
                        out.stale += usize::from(late(press) > STALE_MS);
                    }
                    held.insert((*host, *kind), (index, *when));
                    floor = index + 1;
                }
                None => out.failures.push(format!("(b) {kind:#x} went down on computer {host} doubled or out of order")),
            }
        } else {
            match held.remove(&(*host, *kind)) {
                Some((press, went_down)) => {
                    // How much longer than the hand the other computer held a key that repeats.
                    let let_go = hand_log.sent.iter().find(|s| !s.down && s.kind == *kind && s.at > taken[press].at);
                    if let Some(let_go) = let_go.filter(|_| *kind != LEFT && *kind != hid::KEY_LEFT_SHIFT) {
                        let there = when.saturating_duration_since(went_down);
                        let here = let_go.at.saturating_duration_since(taken[press].at);
                        out.overheld_ms = out.overheld_ms.max(there.saturating_sub(here).as_millis() as u64);
                    }
                }
                None => out.failures.push(format!("(b) {kind:#x} was released on computer {host} without being down")),
            }
        }
    }
    out.keys_lost = out.keys_taken - arrived;
    if out.stale > 0 {
        out.failures.push(format!("(b) stale input: {} presses arrived more than 5 s late", out.stale));
    }
    if out.overheld_ms > OVERHELD_LIMIT_MS {
        out.failures.push(format!(
            "(b) a letter stayed down {} ms longer than under the hand, limit {OVERHELD_LIMIT_MS}",
            out.overheld_ms
        ));
    }
    for (host, kind) in held.keys() {
        out.failures.push(format!("(b) {kind:#x} is left held on computer {host}"));
    }
    // The user's own computer sees the edges the engine did not take and whatever the engine
    // injects there; no key may end down.
    let mut own: Vec<(Instant, u16, bool)> =
        hand_log.sent.iter().filter(|s| !s.taken).map(|s| (s.at, s.kind, s.down)).collect();
    own.extend(got.iter().filter(|g| g.1 == scn.driver).map(|g| (g.0, g.2, g.3)));
    own.sort_by_key(|e| e.0);
    let mut own_down: HashMap<u16, bool> = HashMap::new();
    for (_, kind, down) in own {
        own_down.insert(kind, down);
    }
    for (kind, down) in own_down {
        if down {
            out.failures.push(format!("(b) {kind:#x} is left held on the user's own computer"));
        }
    }
    let stayed = hand_log.sent.iter().filter(|s| !s.taken && s.down).count();
    if scn.holds && scn.ends_on.is_none() && scn.target != scn.driver && stayed > 0 {
        out.failures.push(format!("(c) the user lost the other computer: {stayed} keys stayed on their own"));
    }
    delays.sort_by(|a, b| a.partial_cmp(b).unwrap());
    out.key_delay_ms = (percentile(&delays, 0.5), percentile(&delays, 0.99), delays.last().copied().unwrap_or(0.0));
    if scn.holds && out.keys_lost > 0 {
        out.failures.push(format!("(b) {} keys lost on a link that held", out.keys_lost));
    }
    if scn.holds && scn.ends_on.is_none() {
        let (_, x, y) = rig.hosts[scn.target].mock.cursor_pos();
        let off = (x - cursor_before.1).hypot(y - cursor_before.2);
        if off > 2.0 {
            out.failures.push(format!("(c) the cursor ended {off:.1} units from where the hand left it"));
        }
    }

    // (d) One focus host, named by everybody.
    let actives: Vec<Uuid> = rig.hosts.iter().map(|h| h.engine.snapshot().active_host).collect();
    let free = rig.free();
    if settled {
        if actives.iter().any(|a| *a != actives[0]) {
            out.failures.push(format!("(d) the computers name different focus hosts: {actives:?}"));
        } else if free.len() != 1 || rig.hosts[free[0]].id != actives[0] {
            out.failures.push(format!("(d) cursors are shown on {free:?}, the focus host is {:?}", actives[0]));
        }
        if let Some(end) = scn.ends_on.filter(|end| rig.hosts[*end].id != actives[0]) {
            out.failures.push(format!("(j) the cursor did not end on computer {end}: {:?}", actives[0]));
        }
        // (f) The pin: only ever on the computer the cursor is on, gone by itself when the
        // cursor left, and never something the user cannot turn off.
        let pins = || rig.hosts.iter().map(|h| h.engine.snapshot().stay.map(|s| s.host)).collect::<Vec<_>>();
        if let Some(survives) = scn.pin_survives {
            let want = survives.then_some(actives[0]);
            if !wait_until(Duration::from_secs(2), || pins().iter().all(|p| *p == want)) {
                out.failures.push(format!("(f) the pin is shown as {:?}, expected {want:?} everywhere", pins()));
            }
            if survives {
                let _ = driver.engine.set_stay(false);
                if !wait_until(Duration::from_secs(2), || pins().iter().all(Option::is_none)) {
                    out.failures.push(format!("(f) the pin could not be turned off: {:?}", pins()));
                }
            }
        }
        if pins().iter().flatten().any(|host| *host != actives[0]) {
            out.failures.push(format!("(f) a computer without the cursor is pinned: {:?}", pins()));
        }
        // (c) The hand moves a cursor, and a key lands somewhere.
        let cursors = || rig.hosts.iter().map(|h| h.mock.cursor_pos().1).collect::<Vec<_>>();
        let was = cursors();
        for _ in 0..4 {
            driver.mock.hid(10.0, 0.0);
            std::thread::sleep(Duration::from_millis(8));
        }
        let moved = wait_until(Duration::from_secs(2), || {
            cursors().iter().zip(&was).any(|(now, was)| (now - was - 40.0).abs() < 2.0)
        });
        if !moved {
            out.failures.push(format!("(c) after the fault the hand moves no cursor: {was:?} -> {:?}", cursors()));
        }
        for _ in 0..4 {
            driver.mock.hid(-10.0, 0.0);
            std::thread::sleep(Duration::from_millis(8));
        }
        let marks: Vec<usize> = rig.hosts.iter().map(|h| h.mock.injected().len()).collect();
        let taken = driver.mock.emit(CapturedEvent::Key { usage: hid::KEY_Z, down: true });
        let taken_up = driver.mock.emit(CapturedEvent::Key { usage: hid::KEY_Z, down: false });
        let arrived = !taken
            || wait_until(Duration::from_secs(2), || {
                rig.hosts.iter().zip(&marks).any(|(h, mark)| {
                    let keys: Vec<bool> = h
                        .mock
                        .injected_since(*mark)
                        .into_iter()
                        .filter_map(|(_, e)| match e {
                            InjectedEvent::Key { usage: hid::KEY_Z, down } => Some(down),
                            _ => None,
                        })
                        .collect();
                    keys == [true, false]
                })
            });
        if !arrived || taken != taken_up {
            out.failures.push("(c) after the fault a key typed by the user arrives nowhere".to_string());
        }
    }
    // (c) The emergency hotkey always frees the user's computer.
    driver.mock.emit(CapturedEvent::EmergencyRelease);
    if !driver.mock.wait_for_grab(false, Duration::from_millis(200)) || driver.mock.hid(5.0, 0.0) {
        out.failures.push("(c) the emergency hotkey did not give the user their own cursor".to_string());
    }
    // (e) Nothing left behind: one link and its sessions per peer.
    for (i, host) in rig.hosts.iter().enumerate() {
        let (peers, sessions, _) = host.engine.test_net_counts();
        let others = rig.hosts.len() - 1;
        if settled && (peers != others || sessions != others * 2) {
            out.failures.push(format!("(e) computer {i} holds {peers} links and {sessions} UDP registrations for {others} peers"));
        }
    }
    match Arc::try_unwrap(rig) {
        Ok(rig) => rig.stop(),
        Err(_) => panic!("the rig is still shared"),
    }
    out
}

fn link(i: usize, j: usize, change: impl Fn(&mut Faults) + Send + Sync + 'static) -> Step {
    Step::Link(i, j, Box::new(change))
}

fn base(name: &'static str) -> Scenario {
    Scenario {
        name,
        hosts: 2,
        flip: false,
        driver: 1,
        target: 0,
        steps: Vec::new(),
        fault: (1_000, 1_000),
        run_ms: 6_000,
        holds: true,
        drops_ok: false,
        udp_blocked: false,
        transport: "udp",
        recover_ms: 3_000,
        freeze_ms: 150,
        known: &[],
        sometimes: &[],
        pin_survives: None,
        ends_on: None,
    }
}

/// Total silence between two computers from 1 s into the run, for `ms`.
fn silence(name: &'static str, ms: u64, one_way: Option<bool>) -> Scenario {
    let set = move |on: bool| {
        link(0, 1, move |f| match one_way {
            None => f.silence(on),
            Some(true) => (f.a_to_b.udp_closed, f.a_to_b.tcp_closed) = (on, on),
            Some(false) => (f.b_to_a.udp_closed, f.b_to_a.tcp_closed) = (on, on),
        })
    };
    Scenario {
        steps: vec![(1_000, set(true)), (1_000 + ms, set(false))],
        fault: (1_000, 1_000 + ms),
        run_ms: ms + 5_000,
        holds: ms < 4_000,
        freeze_ms: ms.min(4_000) + 1_500,
        ..base(name)
    }
}

fn awdl(name: &'static str, long: bool) -> Scenario {
    Scenario {
        steps: vec![
            (
                1_000,
                link(0, 1, move |f| {
                    f.radio = Some(Radio {
                        start: Instant::now(),
                        session: 0..9_000_000,
                        long: if long { 2_080_000..5_200_000 } else { 0..0 },
                    })
                }),
            ),
            (10_000, link(0, 1, |f| f.radio = None)),
        ],
        fault: (1_000, 10_000),
        run_ms: 11_500,
        freeze_ms: if long { 520 } else { 200 },
        ..base(name)
    }
}

fn scenarios() -> Vec<Scenario> {
    let udp = |f: &mut Faults, on: bool| (f.a_to_b.udp_closed, f.b_to_a.udp_closed) = (on, on);
    let tcp = |f: &mut Faults, on: bool| (f.a_to_b.tcp_closed, f.b_to_a.tcp_closed) = (on, on);
    let mut all = vec![
        base("clean"),
        Scenario { driver: 0, target: 1, ..base("clean, the owner drives") },
        awdl("awdl session", false),
        awdl("awdl session with long absences", true),
        silence("silence 1 s", 1_000, None),
        silence("silence 3 s", 3_000, None),
        silence("silence 5 s", 5_000, None),
        silence("silence 10 s", 10_000, None),
        silence("silence 30 s", 30_000, None),
        silence("one way 1 s, to the user", 1_000, Some(true)),
        silence("one way 3 s, to the user", 3_000, Some(true)),
        silence("one way 5 s, to the user", 5_000, Some(true)),
        silence("one way 10 s, to the user", 10_000, Some(true)),
        silence("one way 3 s, from the user", 3_000, Some(false)),
        silence("one way 5 s, from the user", 5_000, Some(false)),
        silence("one way 10 s, from the user", 10_000, Some(false)),
        Scenario {
            udp_blocked: true,
            fault: (0, 0),
            run_ms: 8_000,
            transport: "tcp-fallback",
            ..base("udp blocked from the start")
        },
        Scenario {
            udp_blocked: true,
            steps: vec![(6_000, link(0, 1, move |f| udp(f, false)))],
            fault: (0, 6_000),
            run_ms: 10_000,
            ..base("udp blocked from the start, open after 6 s")
        },
        Scenario {
            steps: vec![(1_000, link(0, 1, move |f| udp(f, true)))],
            fault: (1_000, 1_000),
            run_ms: 8_000,
            freeze_ms: 2_600,
            transport: "tcp-fallback",
            ..base("udp blocked later, stays blocked")
        },
        Scenario {
            steps: vec![(1_000, link(0, 1, move |f| udp(f, true))), (7_000, link(0, 1, move |f| udp(f, false)))],
            fault: (1_000, 7_000),
            run_ms: 11_000,
            freeze_ms: 2_600,
            ..base("udp blocked later, then open")
        },
        Scenario {
            steps: vec![
                (1_000, link(0, 1, |f| f.b_to_a.udp_closed = true)),
                (7_000, link(0, 1, |f| f.b_to_a.udp_closed = false)),
            ],
            fault: (1_000, 7_000),
            run_ms: 11_000,
            freeze_ms: 2_600,
            ..base("udp blocked from the user only")
        },
        Scenario {
            steps: vec![(1_000, link(0, 1, move |f| tcp(f, true))), (4_000, link(0, 1, move |f| tcp(f, false)))],
            fault: (1_000, 4_000),
            run_ms: 9_000,
            ..base("tcp stalled 3 s, udp flows")
        },
        Scenario {
            steps: vec![(1_000, link(0, 1, move |f| tcp(f, true))), (11_000, link(0, 1, move |f| tcp(f, false)))],
            fault: (1_000, 11_000),
            run_ms: 16_000,
            holds: false,
            ..base("tcp stalled 10 s, udp flows")
        },
        Scenario {
            steps: vec![(1_000, Step::Reset(0, 1))],
            holds: false,
            freeze_ms: 1_000,
            ..base("connection reset")
        },
        Scenario {
            steps: vec![
                (1_000, link(0, 1, |f| f.silence(true))),
                (1_000, Step::Reset(0, 1)),
                (3_000, link(0, 1, |f| f.silence(false))),
            ],
            fault: (1_000, 3_000),
            run_ms: 8_000,
            holds: false,
            freeze_ms: 1_000,
            ..base("both restart their network (2 s)")
        },
        Scenario {
            steps: vec![(1_000, Step::Move(0, 1))],
            holds: false,
            run_ms: 8_000,
            freeze_ms: 1_000,
            ..base("the user's computer gets a new address")
        },
        Scenario {
            flip: true,
            steps: vec![(1_000, Step::Move(0, 1)), (4_000, Step::Discover(0, 1))],
            fault: (1_000, 4_000),
            holds: false,
            run_ms: 10_000,
            freeze_ms: 4_500,
            // Its old address answers nothing; the new one must not wait for it.
            recover_ms: 600,
            ..base("the other computer gets a new address, announced 3 s later")
        },
        Scenario {
            steps: vec![
                (1_000, Step::Asleep(0, true)),
                (1_100, link(0, 1, |f| f.silence(true))),
                (9_000, Step::Reset(0, 1)),
                (9_000, link(0, 1, |f| f.silence(false))),
                (9_000, Step::Asleep(0, false)),
            ],
            fault: (1_000, 9_000),
            run_ms: 14_000,
            holds: false,
            freeze_ms: 4_500,
            ..base("the other computer sleeps 8 s and wakes")
        },
        Scenario {
            steps: vec![
                (1_000, Step::Asleep(1, true)),
                (1_100, link(0, 1, |f| f.silence(true))),
                (9_000, Step::Reset(0, 1)),
                (9_000, link(0, 1, |f| f.silence(false))),
                (9_000, Step::Asleep(1, false)),
            ],
            fault: (1_000, 9_000),
            run_ms: 14_000,
            holds: false,
            freeze_ms: 4_500,
            ..base("the user's computer sleeps 8 s and wakes")
        },
        Scenario {
            steps: vec![
                (1_000, link(0, 1, |f| f.silence(true))),
                (13_000, Step::Reset(0, 1)),
                (13_000, link(0, 1, |f| f.silence(false))),
            ],
            fault: (1_000, 13_000),
            run_ms: 18_000,
            holds: false,
            freeze_ms: 4_500,
            ..base("the other computer vanishes for 12 s")
        },
        Scenario {
            steps: vec![(
                0,
                link(0, 1, |f| {
                    for dir in [&mut f.a_to_b, &mut f.b_to_a] {
                        dir.udp_dup = true;
                        dir.udp_reorder = true;
                    }
                }),
            )],
            fault: (0, 0),
            run_ms: 8_000,
            ..base("datagrams doubled and reordered")
        },
        Scenario {
            steps: (0..8)
                .flat_map(|i| {
                    [
                        (1_000 + i * 3_000, link(0, 1, |f| f.silence(true))),
                        (2_000 + i * 3_000, link(0, 1, |f| f.silence(false))),
                    ]
                })
                .collect(),
            fault: (1_000, 23_000),
            run_ms: 27_000,
            freeze_ms: 2_500,
            ..base("flapping: down 1 s, up 2 s, eight times")
        },
        Scenario {
            steps: vec![(1_000, link(0, 1, |f| f.silence(true))), (4_000, Step::Emergency), (9_000, link(0, 1, |f| f.silence(false)))],
            fault: (1_000, 9_000),
            run_ms: 13_000,
            holds: false,
            freeze_ms: 3_200,
            ..base("silence 8 s, emergency hotkey after 3 s")
        },
        Scenario {
            steps: vec![(1_000, link(0, 1, move |f| tcp(f, true))), (2_500, Step::Emergency), (9_000, link(0, 1, move |f| tcp(f, false)))],
            fault: (1_000, 9_000),
            run_ms: 13_000,
            holds: false,
            ..base("tcp stalled 8 s, emergency hotkey after 1.5 s")
        },
    ];
    all.push(Scenario {
        steps: (0..4)
            .flat_map(|i| {
                [
                    (1_000 + i * 8_000, link(0, 1, |f| f.silence(true))),
                    (6_000 + i * 8_000, Step::Reset(0, 1)),
                    (6_000 + i * 8_000, link(0, 1, |f| f.silence(false))),
                ]
            })
            .collect(),
        fault: (1_000, 30_000),
        run_ms: 34_000,
        holds: false,
        freeze_ms: 4_500,
        ..base("flapping: down 5 s, up 3 s, four times")
    });
    all.push(Scenario {
        steps: vec![
            (1_000, link(0, 1, |f| f.silence(true))),
            (31_000, link(0, 1, |f| f.silence(false))),
            // A moment later: the relay needs it to listen again, and a computer announces
            // itself only once its network is up.
            (31_200, Step::Announce(0, 1)),
        ],
        fault: (1_000, 31_200),
        run_ms: 36_000,
        holds: false,
        freeze_ms: 4_500,
        // The announcement wakes the dialler: no waiting for the pause between dials.
        recover_ms: 300,
        ..base("silence 30 s, announced on return")
    });
    // Three computers, six seconds of silence on the link between the first two only, with
    // the cursor on each of them in turn. The user sits at the second.
    for (target, name) in [
        "three computers, link 0-1 silent 6 s, cursor on 0",
        "three computers, link 0-1 silent 6 s, cursor on 1",
        "three computers, link 0-1 silent 6 s, cursor on 2",
    ]
    .into_iter()
    .enumerate()
    {
        all.push(Scenario {
            hosts: 3,
            target,
            steps: vec![(1_000, link(0, 1, |f| f.silence(true))), (7_000, link(0, 1, |f| f.silence(false)))],
            fault: (1_000, 7_000),
            run_ms: 12_000,
            holds: target != 0,
            drops_ok: true,
            freeze_ms: if target == 0 { 4_500 } else { 150 },
            ..base(name)
        });
    }
    // The link between the bystander and the computer the user works on, while the user's own
    // link to it is whole; and a bystander's link that is only rebuilt.
    all.push(Scenario {
        hosts: 3,
        target: 2,
        steps: vec![(1_000, link(0, 2, |f| f.silence(true))), (7_000, link(0, 2, |f| f.silence(false)))],
        fault: (1_000, 7_000),
        run_ms: 12_000,
        drops_ok: true,
        ..base("three computers, link 0-2 silent 6 s, cursor on 2")
    });
    all.push(Scenario {
        hosts: 3,
        target: 2,
        steps: vec![(1_000, Step::Reset(0, 1))],
        drops_ok: true,
        ..base("three computers, link 0-1 reset, cursor on 2")
    });
    all.extend(jump_and_pin_scenarios());
    all
}

/// Jump keys and "Stay here" through the same faults. The user sits at computer 1.
fn jump_and_pin_scenarios() -> Vec<Scenario> {
    let silent = |i, j, from: u64, to: u64| {
        [(from, link(i, j, |f| f.silence(true))), (to, link(i, j, |f| f.silence(false)))]
    };
    let mut all = Vec::new();
    // No fault at all: home, to the other computer, and to a third one and back.
    all.push(Scenario {
        hosts: 3,
        steps: vec![(1_000, Step::Jump(1)), (2_000, Step::Jump(2)), (3_000, Step::Jump(0)), (4_000, Step::Jump(2))],
        ends_on: Some(2),
        ..base("jump keys between three computers, no fault")
    });
    // Jumps while the link says nothing for two seconds: home at once, and back out into the
    // silence, where the grant waits for the link like everything else.
    let mut steps: Vec<(u64, Step)> = silent(0, 1, 1_000, 3_000).into();
    steps.extend([(1_500, Step::Jump(1)), (2_200, Step::Jump(0))]);
    steps.sort_by_key(|s| s.0);
    all.push(Scenario {
        steps,
        fault: (1_000, 3_000),
        run_ms: 8_000,
        holds: false,
        freeze_ms: 3_500,
        ends_on: Some(0),
        ..base("jump home and out again during 2 s of silence")
    });
    // A jump onto a computer whose link then dies: the cursor comes home as after a crossing.
    let mut steps: Vec<(u64, Step)> = vec![(500, Step::Jump(2))];
    steps.extend(silent(1, 2, 1_000, 7_000));
    all.push(Scenario {
        hosts: 3,
        steps,
        fault: (1_000, 7_000),
        run_ms: 12_000,
        holds: false,
        drops_ok: true,
        freeze_ms: 4_500,
        ends_on: Some(1),
        ..base("three computers, jump to 2, then link 1-2 silent 6 s")
    });
    // The computer under the cursor falls asleep: a jump to it is refused and not kept, and
    // works again once it is awake.
    all.push(Scenario {
        steps: vec![
            (1_000, Step::Asleep(0, true)),
            (2_500, Step::JumpRefused(0)),
            (3_500, Step::Asleep(0, false)),
            (5_500, Step::Jump(0)),
        ],
        fault: (1_000, 3_500),
        run_ms: 8_000,
        holds: false,
        freeze_ms: 1_500,
        ends_on: Some(0),
        ..base("jump to a sleeping computer is refused, and works after it wakes")
    });
    // The pin through a stall the link rides out: it is still on afterwards.
    let mut steps: Vec<(u64, Step)> = vec![(400, Step::Stay(true))];
    steps.extend(silent(0, 1, 1_000, 3_000));
    all.push(Scenario {
        steps,
        fault: (1_000, 3_000),
        run_ms: 8_000,
        freeze_ms: 3_500,
        pin_survives: Some(true),
        ..base("pinned, silence 2 s: the pin holds")
    });
    // The pinned computer disappears for longer than a link survives: the cursor comes home
    // and nothing stays pinned, also not when the computer is back.
    let mut steps: Vec<(u64, Step)> = vec![(400, Step::Stay(true))];
    steps.extend(silent(0, 1, 1_000, 7_000));
    all.push(Scenario {
        steps,
        fault: (1_000, 7_000),
        run_ms: 12_000,
        holds: false,
        freeze_ms: 4_500,
        pin_survives: Some(false),
        ends_on: Some(1),
        ..base("pinned, silence 6 s: the pin ends with the link")
    });
    // The pinned computer goes to sleep with the cursor on it, and wakes.
    all.push(Scenario {
        steps: vec![(400, Step::Stay(true)), (1_000, Step::Asleep(0, true)), (3_500, Step::Asleep(0, false))],
        fault: (1_000, 3_500),
        run_ms: 8_000,
        holds: false,
        freeze_ms: 1_500,
        pin_survives: Some(false),
        ends_on: Some(1),
        ..base("pinned, the computer sleeps and wakes: the pin ends")
    });
    // Its connection is rebuilt under the pin (what a restart of the network looks like).
    all.push(Scenario {
        steps: vec![(400, Step::Stay(true)), (1_000, Step::Reset(0, 1))],
        holds: false,
        drops_ok: true,
        freeze_ms: 1_500,
        pin_survives: Some(false),
        ends_on: Some(1),
        ..base("pinned, connection reset: the pin ends")
    });
    // A jump away from a pinned computer ends the pin, and the emergency hotkey does too.
    all.push(Scenario {
        hosts: 3,
        steps: vec![(400, Step::Stay(true)), (1_500, Step::Jump(2)), (2_500, Step::Stay(true)), (3_500, Step::Emergency)],
        holds: false,
        freeze_ms: 1_500,
        pin_survives: Some(false),
        ends_on: Some(1),
        ..base("pinned, then a jump, a new pin and the emergency hotkey")
    });
    all
}

fn print_row(o: &Outcome) {
    if std::env::var_os("SEAM_MATRIX_TRACE").is_some() {
        let mut trace = o.trace.clone();
        trace.sort();
        for line in trace {
            println!("trace  | {line}");
        }
    }
    let opt = |v: Option<u64>| v.map_or("-".to_string(), |v| v.to_string());
    let detect = o.detect_ms.map_or("-".to_string(), |(a, b)| format!("{a}/{b}"));
    println!(
        "matrix | {:<58} | detect {:>11} | online {:>6} | settled {:>6} | drops {:>2} | conns {:>2} | freeze {:>5} | keys {:>3} lost {:>2} stale {:>2} overheld {:>5} | key ms {:>6.1} {:>6.1} {:>6.1} | {}",
        o.name,
        detect,
        opt(o.online_ms),
        opt(o.settled_ms),
        o.drops,
        o.connections,
        o.freeze_ms,
        o.keys_taken,
        o.keys_lost,
        o.stale,
        o.overheld_ms,
        o.key_delay_ms.0,
        o.key_delay_ms.1,
        o.key_delay_ms.2,
        if o.failures.is_empty() { "ok".to_string() } else { format!("FAILED: {}", o.failures.join("; ")) }
    );
}

/// Run `scenarios` a few at a time and fail on anything that is not written down as known.
fn run_all(scenarios: Vec<Scenario>, at_once: usize) {
    let mut problems = Vec::new();
    for batch in scenarios.chunks(at_once) {
        let outcomes: Vec<Outcome> = std::thread::scope(|scope| {
            let threads: Vec<_> = batch.iter().map(|scn| scope.spawn(move || run(scn))).collect();
            threads.into_iter().map(|t| t.join().expect("scenario thread")).collect()
        });
        for (scn, outcome) in batch.iter().zip(outcomes) {
            print_row(&outcome);
            for failure in &outcome.failures {
                if !scn.known.iter().chain(scn.sometimes).any(|k| failure.contains(k)) {
                    problems.push(format!("{}: {failure}", scn.name));
                }
            }
            for known in scn.known {
                if !outcome.failures.iter().any(|f| f.contains(known)) {
                    problems.push(format!("{}: listed as known but did not happen: {known}", scn.name));
                }
            }
        }
    }
    assert!(problems.is_empty(), "connection matrix:\n{}", problems.join("\n"));
}

fn selected() -> Vec<Scenario> {
    // `SEAM_MATRIX=<part of a name>` runs only the scenarios whose name contains it.
    let only = std::env::var("SEAM_MATRIX").ok();
    scenarios()
        .into_iter()
        .filter(|s| only.as_ref().is_none_or(|only| s.name.contains(only.as_str())))
        .collect()
}

#[test]
#[cfg_attr(not(windows), ignore = "the relay needs every 127.x.y.z address, which only Windows gives")]
fn the_fault_link_carries_two_engines_and_models_retransmission() {
    use super::fault_link::next_retransmit;
    let t0 = Instant::now();
    let ms = |at: Instant| (at - t0).as_millis() as u64;
    let opened = |after: u64| ms(next_retransmit(t0, t0 + Duration::from_millis(after)));
    // 300 ms, then twice as long each time: at 0.3, 0.9, 2.1, 4.5 s.
    assert_eq!([opened(0), opened(300), opened(301), opened(1_000), opened(3_000)], [300, 300, 900, 2_100, 4_500]);
    let rig = Rig::start(2, false, false);
    // Each computer sees the other at the relay's address, never at its own.
    for (i, host) in rig.hosts.iter().enumerate() {
        let peer = &host.engine.snapshot().peers[0];
        assert_eq!(peer.address, Some(rig.reach(i, 1 - i).ip()));
    }
    let stats = rig.link(0, 1).0.stats();
    assert!(stats.connections >= 2 && stats.udp_forwarded > 0, "{stats:?}");
    rig.stop();
}

/// How many scenarios run side by side on a machine with `processors` of them.
///
/// A scenario is two or three engines with all their threads, the relays between them, a
/// scripted user and a watcher, in real time and with the product's own time limits. Six at
/// once is what a machine with four processors carries. With two processors six of them keep
/// both busy (measured on such a runner: threads that only sleep 2 ms woke up to 0.9 s late,
/// with the whole process using both processors meanwhile), and then every time limit in
/// here measures the crowd and not the product.
fn at_once(processors: usize) -> usize {
    (processors * 3 / 2).clamp(1, 6)
}

/// The whole matrix. About four minutes on four processors or more; `SEAM_MATRIX=<name>` runs
/// a part.
#[test]
#[cfg_attr(not(windows), ignore = "the relay needs every 127.x.y.z address, which only Windows gives")]
fn connection_matrix() {
    let processors = std::thread::available_parallelism().map_or(4, |n| n.get());
    run_all(selected(), at_once(processors));
}

#[test]
fn the_hand_clock_counts_the_hand_and_not_the_wait_for_a_processor() {
    assert_eq!([at_once(1), at_once(2), at_once(4), at_once(16)], [1, 3, 6, 6]);
    let t0 = Instant::now();
    let ms = Duration::from_millis;
    let mut time = HandTime { counted: Duration::ZERO, since: t0, reporting: false };
    // A hand that reports every 8 ms, each report 1 ms long: the wall clock.
    let mut now = t0;
    for _ in 0..50 {
        now += ms(7);
        time.turn(now, true);
        now += ms(1);
        time.turn(now, false);
    }
    assert_eq!(time.at(now), ms(400));
    // Between two looks at the clock it runs on.
    assert_eq!(time.at(now + ms(5)), ms(405));
    // The thread gets no processor for 900 ms: the hand did not move in that time.
    now += ms(900);
    assert_eq!(time.at(now), ms(400) + HAND_WAIT_MAX);
    time.turn(now, true);
    // The engine holds the hand up for 500 ms inside a report: that is a freeze, in full.
    now += ms(500);
    assert_eq!(time.at(now), ms(900) + HAND_WAIT_MAX);
    time.turn(now, false);
    // Late reports are made up for at once: no time passes between them.
    for _ in 0..100 {
        time.turn(now, true);
        time.turn(now, false);
    }
    assert_eq!(time.at(now), ms(900) + HAND_WAIT_MAX);
    // A timer that only ticks every 15.6 ms is still the wall clock.
    let before = time.at(now);
    for _ in 0..10 {
        now += Duration::from_micros(15_600);
        time.turn(now, true);
        time.turn(now, false);
    }
    assert_eq!(time.at(now) - before, Duration::from_micros(156_000));
}

/// Handles this process holds: sockets, threads, events. Windows only; elsewhere the test
/// still counts links and UDP registrations.
fn handle_count() -> u32 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn GetProcessHandleCount(process: isize, count: *mut u32) -> i32;
        }
        let mut count = 0u32;
        // SAFETY: the pseudo-handle of this process and a valid pointer to a `u32`.
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
        count
    }
    #[cfg(not(windows))]
    0
}

/// Memory this process has committed, in bytes. Windows only.
fn committed_bytes() -> usize {
    #[cfg(windows)]
    {
        #[repr(C)]
        #[derive(Default)]
        struct Counters {
            cb: u32,
            page_fault_count: u32,
            peak_working_set_size: usize,
            working_set_size: usize,
            quota_peak_paged_pool_usage: usize,
            quota_paged_pool_usage: usize,
            quota_peak_non_paged_pool_usage: usize,
            quota_non_paged_pool_usage: usize,
            pagefile_usage: usize,
            peak_pagefile_usage: usize,
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
        }
        let mut counters = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Counters::default() };
        // SAFETY: the pseudo-handle of this process and a valid, correctly sized structure.
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
        counters.pagefile_usage
    }
    #[cfg(not(windows))]
    0
}

/// (e) over many cycles: a link that is rebuilt again and again leaves no connection, UDP
/// registration, dialler, socket, thread or memory behind.
#[test]
#[cfg_attr(not(windows), ignore = "the relay needs every 127.x.y.z address, which only Windows gives")]
fn many_reconnects_leave_nothing_behind() {
    let rig = Rig::start(2, false, false);
    let cycle = |rig: &Rig, n: usize| {
        for _ in 0..n {
            let before = rig.link(0, 1).0.stats().connections;
            rig.link(0, 1).0.reset();
            assert!(
                wait_until(Duration::from_secs(10), || {
                    rig.link(0, 1).0.stats().connections > before && rig.connected("udp")
                }),
                "the link did not come back after a reset"
            );
        }
        // Let the old connection's tasks and the relay's threads end.
        std::thread::sleep(Duration::from_millis(1_500));
        (
            handle_count(),
            committed_bytes(),
            rig.hosts.iter().map(|h| h.engine.test_net_counts()).collect::<Vec<_>>(),
        )
    };
    let (warm_handles, warm_bytes, warm_counts) = cycle(&rig, 10);
    let connections = rig.link(0, 1).0.stats().connections;
    let (handles, bytes, counts) = cycle(&rig, 40);
    let made = rig.link(0, 1).0.stats().connections - connections;
    println!(
        "leak | 40 resets: {made} connections, handles {warm_handles} -> {handles}, committed {} -> {} KiB, links/udp/diallers {counts:?}",
        warm_bytes / 1024,
        bytes / 1024
    );
    // Both engines and the relay live in this process; a megabyte per reconnect would be a leak.
    assert!(
        bytes <= warm_bytes + 8 * 1024 * 1024,
        "committed memory grew from {warm_bytes} to {bytes} bytes over 40 reconnects"
    );
    assert_eq!(counts, warm_counts, "links, UDP registrations or diallers piled up");
    for (peers, sessions, _) in &counts {
        assert_eq!((*peers, *sessions), (1, 2));
    }
    // One reset, one new connection: nothing dials in a storm.
    assert!(made <= 44, "{made} connections for 40 resets");
    assert!(
        handles <= warm_handles + 20,
        "handles grew from {warm_handles} to {handles} over 40 reconnects"
    );
    rig.stop();
}

/// A peer that is known both from the address it was joined at and from discovery has two
/// diallers. After a drop they must not both connect: the second connection would replace the
/// first, and every replacement releases held keys and syncs the focus again. Every rig of the
/// matrix is set up this way, and its storm check sees the same thing.
#[test]
#[cfg_attr(not(windows), ignore = "the relay needs every 127.x.y.z address, which only Windows gives")]
fn a_peer_known_from_two_sources_is_connected_once_per_drop() {
    let rig = Rig::start(2, false, false);
    // Computer 1 dials computer 0, and `Rig::start` has announced the address it uses.
    assert_eq!(rig.hosts[1].engine.test_net_counts().2, 2, "two diallers");
    let link = rig.link(0, 1).0;
    let before = link.stats().connections;
    for _ in 0..10 {
        let was = link.stats().connections;
        link.reset();
        assert!(
            wait_until(Duration::from_secs(10), || link.stats().connections > was && rig.connected("udp")),
            "the link did not come back after a reset"
        );
        // Room for a second dialler to arrive, if one is coming.
        std::thread::sleep(Duration::from_millis(700));
    }
    let made = link.stats().connections - before;
    println!("dial | 10 resets with two diallers: {made} connections, diallers {:?}", rig.hosts[1].engine.test_net_counts());
    assert!(made <= 11, "{made} connections for 10 drops");
    assert!(rig.connected("udp"));
    rig.stop();
}
