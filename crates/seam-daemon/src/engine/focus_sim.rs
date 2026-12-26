//! Three real engines without a thread, a socket or a wait: the test takes every job out of
//! every queue itself, in an order that a seed decides, and sets the clock. What the threads of
//! the product do to each other by accident happens here on purpose, thousands of times, and the
//! same seed always does the same.
//!
//! The question is always the same. However the computers were put to sleep, unplugged, cut off,
//! jumped to and released: once everything is awake and connected again, do they agree within a
//! moment where the cursor is, and does every hand move it?
//!
//! Simulated: mock displays, mice and keyboards. `SEAM_SIM_SEED` repeats one run,
//! `SEAM_SIM_RUNS` makes the random test longer.

use std::collections::VecDeque;

use seam_net::UnconnectedPeer;
use seam_platform::CapturedEvent;
use seam_proto::{keymap::hid, Button};

use super::*;
use crate::mock::{MockHandle, MockPlatform};

const CTRL: u16 = hid::KEY_LEFT_CONTROL;
const ALT: u16 = hid::KEY_LEFT_ALT;
const SHIFT: u16 = hid::KEY_LEFT_SHIFT;
const W: u32 = 800;
const H: u32 = 600;

/// How many heartbeats (one a second in the product) the computers get to agree.
const ROUNDS: usize = 3;

/// One thing that happens. A script of these is a run; one that makes no sense in the state it
/// meets does nothing, so any part of a script is a script again and a failure can be shortened.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    /// The next message from one computer to another arrives.
    Deliver { from: usize, to: usize },
    /// The motion waiting between them arrives, ahead of the stream if it is.
    Datagram { from: usize, to: usize },
    /// A computer's inject thread does one job.
    Job(usize),
    /// A computer's control task handles one event.
    Control(usize),
    /// Everything that is under way arrives and is handled.
    Quiet,
    /// Ctrl+Alt+Shift and a key on a computer's own keyboard.
    Hotkey { at: usize, key: u16 },
    /// A computer's own mouse.
    Hand { at: usize, dx: i32, reports: u8 },
    Click(usize),
    Emergency(usize),
    Block { at: usize, reason: InputBlock, on: bool },
    /// The connection between two computers dies. Each of them finds out in its own time.
    Break(usize, usize),
    /// One computer finds out that its connection to another is dead.
    Notice { at: usize, peer: usize },
    Connect(usize, usize),
    Heartbeat(usize),
    /// Seam ends on a computer and starts again. The others find out in their own time.
    Restart(usize),
    /// No report from a peer for so long that its lease ends.
    LeaseEnds { at: usize, peer: usize },
    /// The computer stood still without a word from the system (a suspend nobody announced).
    Gap(usize),
    /// 0: the usual display, 1: another one, 2: none.
    Displays { at: usize, kind: u8 },
    Wait(u16),
}

struct Link {
    conn: u64,
    far: UnconnectedPeer,
    alive: bool,
}

/// What one computer has between its queues and its threads.
struct Node {
    engine: Engine,
    mock: MockHandle,
    id: HostId,
    dir: PathBuf,
    receiver: ReceiverTracker,
    replay: motion_replay::MotionReplay,
    control: VecDeque<NetEvent>,
    displays: Vec<DisplayInfo>,
}

impl Node {
    fn shared(&self) -> &Arc<SharedEngine> {
        &self.engine.shared
    }

    fn hot(&self) -> std::sync::MutexGuard<'_, HotState> {
        self.engine.shared.hot.lock().unwrap()
    }

    /// Seam starts on computer `i`.
    fn start(i: usize, setup: Setup, clock: &Arc<AtomicU64>) -> Self {
        let id = HostId::from_u128(7001 + i as u128);
        let dir = std::env::temp_dir().join(format!("seam-sim-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (mock, backend) = MockPlatform::with_os([Os::Windows, Os::MacOs, Os::Windows][i], screen(i, 0));
        mock.set_cursor_pos(i as u32 + 1, 300.0, 300.0);
        let opts = EngineStartOptions {
            enable_mdns: false,
            host_id: Some(id),
            host_name: Some(format!("computer {i}")),
            stepped: Some(Arc::clone(clock)),
            old_focus_rules: setup.old[i],
            ..EngineStartOptions::default()
        };
        let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
        let mut options = engine.snapshot().options;
        options.combine_devices = setup.combine;
        engine.set_options(options);
        {
            let mut hot = engine.shared.hot.lock().unwrap();
            let _ = if i == 0 { hot.session.enter_space_as_creator() } else { hot.session.enter_space_as_joiner() };
        }
        Self {
            engine,
            mock,
            id,
            dir,
            receiver: ReceiverTracker::default(),
            replay: motion_replay::MotionReplay::new(None),
            control: VecDeque::new(),
            displays: screen(i, 0),
        }
    }

    fn stop(&self) {
        self.engine.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn focus(&self) -> FocusState {
        self.hot().session.focus()
    }
}

struct Sim {
    setup: Setup,
    nodes: Vec<Node>,
    /// `links[from][to]`
    links: Vec<Vec<Option<Link>>>,
    clock: Arc<AtomicU64>,
    next_conn: u64,
}

fn screen(host: usize, kind: u8) -> Vec<DisplayInfo> {
    let display = |id, width, height| DisplayInfo {
        id,
        name: format!("Display {id}"),
        local_x: 0,
        local_y: 0,
        width,
        height,
        scale: 1.0,
        primary: true,
    };
    match kind {
        0 => vec![display(host as u32 + 1, W, H)],
        1 => vec![display(host as u32 + 11, 1024, 768)],
        _ => Vec::new(),
    }
}

/// How a run is set up.
#[derive(Debug, Clone, Copy)]
struct Setup {
    combine: bool,
    /// Computers that keep the rules of 0.8.5 for the cursor.
    old: [bool; 3],
}

const NEW: Setup = Setup { combine: true, old: [false; 3] };

impl Sim {
    /// Three computers side by side in one Space, the cursor on the first.
    fn new(setup: Setup) -> Self {
        let clock = Arc::new(AtomicU64::new(10_000));
        let nodes = (0..3).map(|i| Node::start(i, setup, &clock)).collect();
        let mut sim = Self {
            setup,
            nodes,
            links: (0..3).map(|_| (0..3).map(|_| None).collect()).collect(),
            clock,
            next_conn: 1,
        };
        sim.place();
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            sim.run(Op::Connect(a, b));
            sim.run(Op::Quiet);
        }
        sim.heartbeats();
        assert!(sim.disagreement().is_none(), "the start: {}", sim.report());
        sim
    }

    /// The displays of all computers, side by side, on every computer. How a layout travels and
    /// who may change it is not the subject here.
    fn place(&self) {
        let mut gx = 0;
        let mut placements = Vec::new();
        for node in &self.nodes {
            for d in &node.displays {
                placements.push(seam_proto::Placement {
                    host: node.id,
                    display_id: d.id,
                    gx,
                    gy: 0,
                    w: d.width,
                    h: d.height,
                });
                gx += d.width as i32;
            }
        }
        self.place_on(&placements);
    }

    fn place_on(&self, placements: &[seam_proto::Placement]) {
        for node in &self.nodes {
            let mut state = node.shared().state.lock().unwrap();
            placements.clone_into(&mut state.layout.placements);
            state.layout.version += 1;
            let mut hot = node.hot();
            hot.set_space(&state);
        }
    }

    fn info(&self, i: usize) -> HostInfo {
        HostInfo {
            id: self.nodes[i].id,
            name: format!("computer {i}"),
            os: self.nodes[i].hot().session.local_os(),
            displays: self.nodes[i].displays.clone(),
        }
    }

    fn index(&self, id: HostId) -> usize {
        self.nodes.iter().position(|n| n.id == id).unwrap()
    }

    /// One message from `from` to `to`. Returns whether there was one.
    fn deliver(&mut self, from: usize, to: usize) -> bool {
        let Some(link) = self.links[from][to].as_mut().filter(|l| l.alive) else { return false };
        let Some(message) = link.far.next_message() else { return false };
        let from = self.nodes[from].id;
        let to = &mut self.nodes[to];
        if seam_net::is_input_message(&message) {
            enqueue_inject(&to.shared().inject_tx, InjectJob::Message { from, message, receipt: None });
        } else {
            to.control.push_back(NetEvent::Message { from, message });
        }
        true
    }

    fn datagram(&mut self, from: usize, to: usize) -> bool {
        let Some(link) = self.links[from][to].as_ref().filter(|l| l.alive) else { return false };
        let Some(motion) = link.far.next_motion() else { return false };
        let from = self.nodes[from].id;
        enqueue_inject(&self.nodes[to].shared().inject_tx, InjectJob::Motion { from, motion, receipt: None, at: Instant::now() });
        true
    }

    fn job(&mut self, i: usize) -> bool {
        let node = &mut self.nodes[i];
        let Ok(job) = node.engine.stepped_jobs.as_ref().unwrap().try_recv() else { return false };
        let shared = Arc::clone(&node.engine.shared);
        run_inject_job(&shared, &mut node.receiver, &mut node.replay, true, job);
        let held: Vec<_> = node.replay.flush_timed().collect();
        for (from, motion, receipt) in held {
            handle_remote_motion(&shared, &mut node.receiver, from, motion, receipt);
        }
        true
    }

    fn control(&mut self, i: usize) -> bool {
        let Some(event) = self.nodes[i].control.pop_front() else { return false };
        // Layouts are placed by hand.
        if !matches!(event, NetEvent::Message { .. }) {
            handle_net_event(&self.nodes[i].engine.shared.clone(), event);
            self.place();
        }
        true
    }

    /// Everything under way arrives. The messages that answer each other must come to an end.
    fn quiet(&mut self) {
        for turn in 0.. {
            let mut any = false;
            for i in 0..3 {
                any |= self.job(i);
                any |= self.control(i);
                for j in (0..3).filter(|j| *j != i) {
                    any |= self.deliver(i, j);
                    any |= self.datagram(i, j);
                }
            }
            if !any {
                return;
            }
            assert!(turn < 5_000, "the computers never stop answering each other\n{}", self.report());
        }
    }

    fn drop_side(&mut self, at: usize, peer: usize, replaced: bool) {
        let Some(link) = self.links[at][peer].take() else { return };
        let host_id = self.nodes[peer].id;
        let node = &mut self.nodes[at];
        enqueue_inject(&node.shared().inject_tx, InjectJob::PeerConnectionLost { peer_id: host_id });
        node.control.push_back(if replaced {
            NetEvent::PeerLinkReplaced { host_id }
        } else {
            NetEvent::PeerDisconnected { host_id, conn_id: link.conn, timed_out: false, reason: "simulated".into() }
        });
    }

    fn connect(&mut self, a: usize, b: usize) {
        for (at, peer) in [(a, b), (b, a)] {
            self.drop_side(at, peer, true);
        }
        for (at, peer) in [(a, b), (b, a)] {
            let host = self.info(peer);
            let conn = self.next_conn;
            self.next_conn += 1;
            let (sender, far) = PeerHandle::unconnected(host.id, conn, host.os);
            self.links[at][peer] = Some(Link { conn, far, alive: true });
            let node = &mut self.nodes[at];
            enqueue_inject(
                &node.shared().inject_tx,
                InjectJob::PeerConnected { peer_id: host.id, os: host.os, sender: sender.clone() },
            );
            node.control.push_back(NetEvent::PeerConnected {
                host,
                addr: "127.0.0.1:1".parse().unwrap(),
                remote_static_pub: [0; 32],
                sender,
            });
        }
    }

    fn key(&self, at: usize, usage: u16, down: bool) -> bool {
        self.nodes[at].mock.emit(CapturedEvent::Key { usage, down })
    }

    fn hotkey(&self, at: usize, key: u16) {
        for (usage, down) in [(CTRL, true), (ALT, true), (SHIFT, true), (key, true), (key, false), (SHIFT, false), (ALT, false), (CTRL, false)] {
            self.key(at, usage, down);
        }
    }

    /// One report of a computer's own mouse: the system moves the cursor unless Seam hides it.
    fn hand(&self, at: usize, dx: f64) {
        let mock = &self.nodes[at].mock;
        let (display, x, y) = mock.cursor_pos();
        if mock.is_grabbed() {
            mock.emit(CapturedEvent::Move { x, y, dx, dy: 0.0 });
            return;
        }
        let Some(d) = self.nodes[at].displays.first() else { return };
        let x = (x + dx).clamp(0.0, f64::from(d.width) - 1.0);
        let y = y.clamp(0.0, f64::from(d.height) - 1.0);
        mock.set_cursor_pos(if display == d.id { display } else { d.id }, x, y);
        mock.emit(CapturedEvent::Move { x, y, dx, dy: 0.0 });
    }

    fn run(&mut self, op: Op) {
        match op {
            Op::Deliver { from, to } => {
                self.deliver(from, to);
            }
            Op::Datagram { from, to } => {
                self.datagram(from, to);
            }
            Op::Job(i) => {
                self.job(i);
            }
            Op::Control(i) => {
                self.control(i);
            }
            Op::Quiet => self.quiet(),
            Op::Hotkey { at, key } => self.hotkey(at, key),
            Op::Hand { at, dx, reports } => (0..reports).for_each(|_| self.hand(at, f64::from(dx))),
            Op::Click(at) => {
                for down in [true, false] {
                    self.nodes[at].mock.emit(CapturedEvent::Button { button: Button::Left, down });
                }
            }
            Op::Emergency(at) => {
                self.nodes[at].mock.emit(CapturedEvent::EmergencyRelease);
                assert!(!self.nodes[at].mock.is_grabbed(), "the emergency release frees computer {at} at once");
                let hot = self.nodes[at].hot();
                assert!(hot.session.local_pointer() || hot.input.blocked());
            }
            Op::Block { at, reason, on } => availability::set_block(self.nodes[at].shared(), reason, on),
            Op::Break(a, b) => {
                for (a, b) in [(a, b), (b, a)] {
                    if let Some(link) = self.links[a][b].as_mut() {
                        link.alive = false;
                    }
                }
            }
            Op::Notice { at, peer } => {
                if self.links[at][peer].as_ref().is_some_and(|l| !l.alive) {
                    self.drop_side(at, peer, false);
                }
            }
            Op::Connect(a, b) => self.connect(a, b),
            Op::Heartbeat(at) => {
                if !self.nodes[at].hot().peer_routes.is_empty() {
                    let _ = self.nodes[at].shared().inject_tx.try_send(InjectJob::Heartbeat);
                }
            }
            Op::Restart(at) => {
                for peer in (0..3).filter(|peer| *peer != at) {
                    self.links[at][peer] = None;
                    if let Some(link) = self.links[peer][at].as_mut() {
                        link.alive = false;
                    }
                }
                self.nodes[at].stop();
                self.nodes[at] = Node::start(at, self.setup, &self.clock);
                let _ = self.nodes[at].hot().session.enter_space_as_joiner();
                self.place();
            }
            Op::LeaseEnds { at, peer } => {
                availability::end_lease(&self.nodes[at].engine.shared, self.nodes[peer].id);
            }
            Op::Gap(at) => {
                let shared = &self.nodes[at].engine.shared;
                let mut hot = shared.hot.lock().unwrap();
                let actions = hot.resume_after_gap(seam_platform::uptime_ms() + 60_000);
                hot.resume_after_gap(seam_platform::uptime_ms());
                let effects = resolve_focus_actions(&mut hot, actions);
                drop(hot);
                effects.execute(shared);
            }
            Op::Displays { at, kind } => {
                let displays = screen(at, kind);
                self.nodes[at].mock.set_displays(displays.clone());
                self.nodes[at].displays = displays;
                handle_displays_changed(&self.nodes[at].engine.shared);
                for node in &self.nodes {
                    let mut state = node.shared().state.lock().unwrap();
                    if let Some(peer) = state.peers.get_mut(&self.nodes[at].id) {
                        peer.host.displays.clone_from(&self.nodes[at].displays);
                    }
                }
                self.place();
                profiles::hand_off_headless_focus(&self.nodes[at].engine.shared);
            }
            Op::Wait(ms) => {
                self.clock.fetch_add(u64::from(ms), Ordering::Relaxed);
            }
        }
    }

    /// One second of the product's own housekeeping, with everything arriving.
    fn heartbeats(&mut self) {
        self.clock.fetch_add(1_000, Ordering::Relaxed);
        for i in 0..3 {
            self.run(Op::Heartbeat(i));
        }
        self.quiet();
    }

    /// Everybody awake, with a display, and connected. Nothing else is touched: no key, no mouse.
    fn heal(&mut self) {
        for at in 0..3 {
            for reason in [InputBlock::System, InputBlock::Display, InputBlock::Desktop, InputBlock::Lock, InputBlock::Injection] {
                self.run(Op::Block { at, reason, on: false });
            }
            self.run(Op::Displays { at, kind: 0 });
        }
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            if !self.links[a][b].as_ref().is_some_and(|l| l.alive) || self.links[b][a].is_none() {
                self.run(Op::Connect(a, b));
            }
        }
        self.quiet();
    }

    /// What is wrong, when the computers do not agree about the cursor.
    fn disagreement(&self) -> Option<String> {
        let focus: Vec<_> = self.nodes.iter().map(Node::focus).collect();
        // All of them have just started: nobody has sent the cursor anywhere yet, and each
        // computer has its own until somebody does.
        if focus.iter().all(|f| f.epoch == 0) && self.nodes.iter().all(|n| n.hot().session.local_pointer()) {
            return None;
        }
        if focus.iter().any(|f| *f != focus[0]) {
            return Some("the computers disagree".into());
        }
        for (i, node) in self.nodes.iter().enumerate() {
            let (grabbed, own) = {
                let hot = node.hot();
                (hot.session.is_grabbed(), hot.session.local_pointer())
            };
            if grabbed == own || node.mock.is_grabbed() != grabbed {
                return Some(format!("computer {i}: grabbed {grabbed}, really {}, its own cursor {own}", node.mock.is_grabbed()));
            }
        }
        None
    }

    /// Heartbeats until the computers agree, at most [`ROUNDS`].
    fn settle(&mut self) -> Result<usize, String> {
        for round in 0..=ROUNDS {
            let Some(wrong) = self.disagreement() else { return Ok(round) };
            if round == ROUNDS {
                return Err(wrong);
            }
            self.heartbeats();
        }
        unreachable!()
    }

    /// Every hand moves a cursor: its own, or the one on the computer that has it.
    fn hands_work(&mut self) -> Result<(), String> {
        for at in 0..3 {
            // Both ways and twice: the cursor may stand at an edge, and the first report after a
            // lost connection carries what the hand did meanwhile.
            let moves = [9.0, 9.0, -9.0, -9.0].into_iter().any(|dx| {
                if !self.nodes[at].mock.is_grabbed() {
                    return true;
                }
                let holder = self.index(self.nodes[at].focus().host);
                let before = self.nodes[holder].mock.cursor_pos();
                for _ in 0..3 {
                    self.hand(at, dx);
                }
                self.quiet();
                self.nodes[holder].mock.cursor_pos() != before || !self.nodes[at].mock.is_grabbed()
            });
            if !moves {
                return Err(format!("the hand at computer {at} moves nothing"));
            }
        }
        Ok(())
    }

    /// Jump keys from every keyboard to every computer, and the crossings by hand.
    fn jumps_work(&mut self) -> Result<(), String> {
        for at in 0..3 {
            for (to, key) in [(1, hid::KEY_2), (2, hid::KEY_3), (0, hid::KEY_1)] {
                self.hotkey(at, key);
                self.quiet();
                if self.setup.old.contains(&true) {
                    // A newer computer brings an older one back with its next reports.
                    self.settle()?;
                }
                let there = self.nodes.iter().all(|n| n.focus().host == self.nodes[to].id);
                if let Some(wrong) = self.disagreement().or_else(|| (!there).then(|| "the cursor is elsewhere".into())) {
                    return Err(format!("jump from keyboard {at} to computer {to}: {wrong}"));
                }
                self.hands_work().map_err(|e| format!("after the jump from {at} to {to}: {e}"))?;
            }
        }
        Ok(())
    }

    /// The question of this file. `Ok` is the number of heartbeats it took.
    fn verdict(&mut self) -> Result<usize, String> {
        self.heal();
        let all = |sim: &mut Self| {
            let rounds = sim.settle()?;
            // A computer whose lease ended takes nothing from its peer before the next report.
            sim.heartbeats();
            sim.hands_work()?;
            sim.settle()?;
            sim.jumps_work()?;
            Ok(rounds)
        };
        all(self).map_err(|e: String| format!("{e}\n{}", self.report()))
    }

    fn report(&self) -> String {
        self.nodes.iter().map(|n| n.engine.focus_report()).collect::<Vec<_>>().join("\n")
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        self.nodes.iter().for_each(Node::stop);
    }
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Neighbouring seeds must not start alike.
        Self((seed ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xbf58_476d_1ce4_e5b9) | 1)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) % n
    }
}

/// A random script. `faults` adds broken connections, ended leases and unannounced suspends.
fn script(seed: u64, steps: usize, faults: bool) -> Vec<Op> {
    let mut rng = Rng::new(seed);
    (0..steps)
        .map(|_| {
            let at = rng.below(3) as usize;
            let peer = (at + 1 + rng.below(2) as usize) % 3;
            match rng.below(if faults { 109 } else { 96 }) {
                0..=24 => Op::Deliver { from: at, to: peer },
                25..=28 => Op::Datagram { from: at, to: peer },
                29..=48 => Op::Job(at),
                49..=53 => Op::Control(at),
                54..=56 => Op::Quiet,
                57..=66 => {
                    let keys = [hid::KEY_1, hid::KEY_2, hid::KEY_3, hid::KEY_RIGHT_BRACKET, hid::KEY_GRAVE, hid::KEY_0];
                    Op::Hotkey { at, key: keys[rng.below(6) as usize] }
                }
                67..=74 => Op::Hand { at, dx: if rng.below(2) == 0 { 90 } else { -90 }, reports: 1 + rng.below(12) as u8 },
                75..=76 => Op::Click(at),
                77 => Op::Emergency(at),
                78..=87 => {
                    let reasons = [InputBlock::Display, InputBlock::Display, InputBlock::System, InputBlock::Lock, InputBlock::Desktop];
                    Op::Block { at, reason: reasons[rng.below(5) as usize], on: rng.below(5) < 2 }
                }
                88..=90 => Op::Heartbeat(at),
                91..=92 => Op::Displays { at, kind: [0, 0, 1, 2][rng.below(4) as usize] },
                93..=95 => Op::Wait([5, 40, 200, 500, 1100][rng.below(5) as usize]),
                96..=98 => Op::Break(at, peer),
                99..=101 => Op::Notice { at, peer },
                102..=105 => Op::Connect(at, peer),
                106 => Op::LeaseEnds { at, peer },
                107 => Op::Restart(at),
                _ => Op::Gap(at),
            }
        })
        .collect()
}

fn play(setup: Setup, ops: &[Op]) -> Result<usize, String> {
    let mut sim = Sim::new(setup);
    for op in ops {
        sim.run(*op);
    }
    sim.verdict()
}

/// The same failure from as few steps as simple cutting finds.
fn shorten(setup: Setup, mut ops: Vec<Op>) -> Vec<Op> {
    let mut piece = (ops.len() / 2).max(1);
    loop {
        let mut from = 0;
        let mut cut = false;
        while from < ops.len() {
            let mut fewer = ops.clone();
            fewer.drain(from..(from + piece).min(ops.len()));
            if play(setup, &fewer).is_err() {
                ops = fewer;
                cut = true;
            } else {
                from += piece;
            }
        }
        if piece == 1 && !cut {
            return ops;
        }
        piece = (piece / 2).max(1);
    }
}

fn number(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

/// Random scripts; returns how many runs needed how many heartbeats to agree.
fn many(setup: Setup, faults: bool, runs: u64) -> [u32; ROUNDS + 1] {
    let seeds = match number("SEAM_SIM_SEED") {
        Some(seed) => vec![seed],
        None => (1..=number("SEAM_SIM_RUNS").unwrap_or(runs)).collect(),
    };
    let steps = number("SEAM_SIM_STEPS").unwrap_or(300) as usize;
    let mut took = [0; ROUNDS + 1];
    let mut failed = Vec::new();
    for seed in &seeds {
        let ops = script(*seed, steps, faults);
        match play(setup, &ops) {
            Ok(rounds) => took[rounds] += 1,
            Err(wrong) => {
                println!("seed {seed}: {wrong}");
                failed.push(*seed);
            }
        }
    }
    println!("{setup:?}, faults {faults}: {} runs, heartbeats until they agreed {took:?}, failed {}", seeds.len(), failed.len());
    if setup.old != [false; 3] {
        return took;
    }
    if std::env::var_os("SEAM_SIM_ALL").is_some() {
        for seed in failed.iter().take(40) {
            let ops = shorten(setup, script(*seed, steps, faults));
            let wrong = play(setup, &ops).unwrap_err();
            println!("SHORT {seed}: {ops:?}\n   {wrong}");
        }
        assert!(failed.is_empty());
    }
    if let Some(seed) = failed.first() {
        let ops = shorten(setup, script(*seed, steps, faults));
        let wrong = play(setup, &ops).unwrap_err();
        panic!("{} of {} runs failed; seed {seed} shortened to\n{ops:#?}\n{wrong}", failed.len(), seeds.len());
    }
    took
}

#[test]
fn after_any_order_of_events_the_computers_agree_and_every_hand_moves_a_cursor() {
    many(NEW, false, 60);
}

#[test]
fn with_separate_devices_too_the_computers_agree_and_every_hand_moves_a_cursor() {
    many(Setup { combine: false, ..NEW }, false, 60);
    many(Setup { combine: false, ..NEW }, true, 60);
}

#[test]
fn after_broken_links_too_the_computers_agree_and_every_hand_moves_a_cursor() {
    many(NEW, true, 60);
}

const OLD: Setup = Setup { old: [true; 3], ..NEW };

/// Every way found to make computers of 0.8.5 disagree for good, each as short as it gets.
#[test]
fn what_parted_the_computers_for_good_does_so_no_more() {
    let jump = |at, key| Op::Hotkey { at, key };
    for (what, ops) in [
        // The computer the cursor is sent to once used its own emergency release.
        (
            "a jump to a computer after its emergency release",
            vec![Op::Emergency(1), Op::Quiet, Op::Emergency(0), Op::Quiet, jump(0, hid::KEY_2), Op::Quiet],
        ),
        // Both computers give the cursor to the third under the same number.
        ("two keyboards jump at once", vec![jump(0, hid::KEY_2), Op::Quiet, jump(0, hid::KEY_3), jump(1, hid::KEY_3)]),
        // A claim that names a computer not heard for a moment is dropped, and was said once.
        (
            "a jump while a peer counts as gone",
            vec![Op::LeaseEnds { at: 2, peer: 1 }, jump(0, hid::KEY_2), Op::Quiet],
        ),
    ] {
        for combine in [true, false] {
            let wrong = |setup| {
                let mut sim = Sim::new(Setup { combine, ..setup });
                ops.iter().for_each(|op| sim.run(*op));
                sim.heal();
                sim.settle().and_then(|rounds| sim.hands_work().map(|()| rounds))
            };
            let old = wrong(OLD);
            println!("{what}, combine {combine}, 0.8.5: {old:?}");
            assert!(old.is_err(), "{what}, combine {combine}: 0.8.5 is not reproduced");
            assert!(wrong(NEW).is_ok_and(|rounds| rounds <= 1), "{what}, combine {combine}");
        }
    }
}

/// A computer of 0.8.5 still ignores the cursor sent to it after its emergency release, but a
/// newer sender repeats where the cursor is, and that it accepts. With the second report: the
/// first one after a change does not go to the computer the claim names (see `says_focus`).
#[test]
fn an_older_computer_is_brought_back_by_a_newer_one() {
    let mut sim = Sim::new(Setup { old: [false, true, true], ..NEW });
    for op in [Op::Emergency(1), Op::Quiet, Op::Emergency(0), Op::Quiet, Op::Hotkey { at: 0, key: hid::KEY_2 }, Op::Quiet] {
        sim.run(op);
    }
    assert!(sim.disagreement().is_some());
    assert_eq!(sim.settle(), Ok(2));
}

/// Seam starts, and the computer is locked before it has heard where the cursor is. Its reports
/// named that moment as "everything up to number 0 is void", a number no peer takes: they threw
/// every report away, and the computer stayed out of reach until it was locked once more.
#[test]
fn a_computer_locked_right_after_the_start_is_heard_when_it_is_unlocked() {
    let mut sim = Sim::new(NEW);
    sim.run(Op::Restart(2));
    sim.run(Op::Block { at: 2, reason: InputBlock::Lock, on: true });
    sim.run(Op::Block { at: 2, reason: InputBlock::Lock, on: false });
    assert!(sim.verdict().is_ok_and(|rounds| rounds <= 1));
}

/// A report of the last connection, dealt with when the next one is already up, says that the
/// computer sleeps, under a number that the reports of the new connection reach much later.
#[test]
fn a_late_report_of_the_old_connection_says_nothing_about_the_new_one() {
    let mut sim = Sim::new(NEW);
    for _ in 0..50 {
        sim.heartbeats();
    }
    sim.run(Op::Block { at: 2, reason: InputBlock::System, on: true });
    while sim.deliver(2, 0) {}
    sim.run(Op::Restart(2));
    sim.run(Op::Connect(0, 2));
    while sim.control(0) {}
    assert!(sim.verdict().is_ok_and(|rounds| rounds <= 1));
}

/// A third computer repeats what it has just heard, and on its own link that can overtake the
/// grant itself. The computer that is being given the cursor must not show it before it knows
/// where: its own mouse would move it from the wrong place, and what the hand had sent on the
/// way would be lost.
#[test]
fn a_repeated_claim_does_not_overtake_the_grant_it_repeats() {
    let mut sim = Sim::new(NEW);
    sim.heartbeats();
    assert!(sim.nodes[1].mock.is_grabbed());
    sim.run(Op::Hotkey { at: 0, key: hid::KEY_2 });
    // The third computer hears of it and its heartbeat is due at that moment.
    while sim.deliver(0, 2) || sim.control(2) || sim.job(2) {}
    assert_eq!(sim.nodes[2].focus().host, sim.nodes[1].id);
    sim.run(Op::Heartbeat(2));
    while sim.job(2) {}
    while sim.deliver(2, 1) || sim.control(1) || sim.job(1) {}
    assert!(sim.nodes[1].mock.is_grabbed(), "shown before the grant said where");
    // The grant arrives. A second later everybody has said it to everybody.
    sim.quiet();
    assert!(!sim.nodes[1].mock.is_grabbed());
    sim.heartbeats();
    sim.heartbeats();
    assert_eq!(sim.disagreement(), None);
}

/// The mouse called back to the Space goes on from where its count was.
#[test]
fn a_mouse_called_back_moves_the_cursor_at_once() {
    let mut sim = Sim::new(NEW);
    sim.run(Op::Hand { at: 1, dx: -9, reports: 20 });
    sim.quiet();
    sim.run(Op::Block { at: 1, reason: InputBlock::Display, on: true });
    sim.run(Op::Block { at: 1, reason: InputBlock::Display, on: false });
    sim.quiet();
    assert!(!sim.nodes[1].mock.is_grabbed(), "after its displays woke, a computer starts on its own");
    sim.run(Op::Click(0));
    sim.quiet();
    assert!(sim.nodes[1].mock.is_grabbed(), "the click calls its mouse back");
    let before = sim.nodes[0].mock.cursor_pos().1;
    sim.hand(1, 9.0);
    sim.quiet();
    assert_eq!(sim.nodes[0].mock.cursor_pos().1 - before, 9.0);
}

/// How often computers of different versions still disagree: each line is one mix. Numbers, not
/// a pass or a fail; a mix must never be worse than three computers of 0.8.5.
#[test]
#[ignore = "a table of numbers for a person to read"]
fn versions_mixed() {
    for combine in [true, false] {
        for mask in 0..8 {
            many(Setup { combine, old: [mask & 1 != 0, mask & 2 != 0, mask & 4 != 0] }, true, 200);
        }
    }
}

/// A monitor that changes while a connection is being made: the handshake names the old ones.
#[test]
fn a_new_connection_hears_the_monitors_of_now() {
    let mut sim = Sim::new(NEW);
    sim.connect(0, 1);
    sim.run(Op::Displays { at: 0, kind: 1 });
    while sim.control(0) {}
    let far = &mut sim.links[0][1].as_mut().unwrap().far;
    let said: Vec<_> = std::iter::from_fn(|| far.next_message())
        .filter_map(|m| if let Message::Displays { displays } = m { Some(displays) } else { None })
        .collect();
    assert_eq!(said.last(), Some(&screen(0, 1)));
}

mod border_hand;
