//! Seeded, reproducible random stress test for the Seam engine (loopback, mock devices only).
//!
//! Generates long random scripts for two and three computers mixing movement, fast there-and-back,
//! drags, held keys and modifiers, typing, translated shortcuts ("By meaning"), jump keys
//! (including to sleeping, missing, or busy computers, and repeatedly), "Stay here" on and off on
//! either side, "By meaning" toggled mid-use, clipboard copies, link silence, loss, reordering and
//! reconnects, a computer leaving and coming back, monitor changes, and the emergency release at
//! any moment.
//!
//! Everything here is simulated on loopback with mock backends. No real hooks, cursor, clipboard
//! or audio are touched.
//!
//! Environment variables for the ignored long run (`random_stress_long`):
//! - `SEAM_STRESS_SCRIPTS`: number of scripts to run (default 120)
//! - `SEAM_STRESS_START_SEED`: first seed (default 1)
//! - `SEAM_STRESS_SEED`: replay one exact seed of the long run (also works on `random_stress_short`)
//! - `SEAM_STRESS_MINUTES`: if set, keep running new seeds until at least this many minutes pass
//! - `SEAM_STRESS_FAIL_FAST=1`: stop after the first failing seed (and shrink it)
//! - `SEAM_STRESS_SHRINK=0`: do not shorten a failing script
//!
//! The short suite (`random_stress_short`) plays its own scripts: a profile chosen per seed and
//! the first 22 actions. `SEAM_STRESS_SEED=107` is therefore not the short suite's seed 107.
//! - `SEAM_STRESS_SHORT_SEED`: play one seed of the short suite alone
//! - `SEAM_STRESS_REPEAT`: play each of the short suite's scripts this many times (default 1)

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicU8, Ordering};

use super::crossing_bench::{
    jitter, pace, report_in_handover, Hand as BenchHand, Reference, TOLERANCE,
};
use super::fault_link::{FaultLink, Faults, Radio};
use super::*;
use crate::engine::test_link::LinkShape;
use crate::mock::{MacFilter, MacWarp, MockHandle, OsPointerModel};
use crate::Snapshot;
use seam_clipboard::ClipboardContent;
use seam_platform::InputBlock;

const W: f64 = 1440.0;
const H: f64 = 900.0;
const EMERGENCY_LIMIT: Duration = Duration::from_millis(200);
/// How long the final check waits for a relay to deliver, or lose with its connection, what a
/// stalled control stream held. The longest stall a script makes is 6.4 s; the retransmission
/// after that one comes 9.3 s after the first sending.
const STREAM_DELIVERY_LIMIT: Duration = Duration::from_secs(12);
const LCTRL: u16 = hid::KEY_LEFT_CONTROL;
const RCTRL: u16 = hid::KEY_RIGHT_CONTROL;
const LSHIFT: u16 = hid::KEY_LEFT_SHIFT;
const RSHIFT: u16 = hid::KEY_RIGHT_SHIFT;
const LALT: u16 = hid::KEY_LEFT_ALT;
const RALT: u16 = hid::KEY_RIGHT_ALT;
const LGUI: u16 = hid::KEY_LEFT_GUI;
/// Modifiers used by our scripted Seam hotkeys (uses right Ctrl/Shift to collide less with
/// left-side shortcut chords, while still matching Seam's physical modifier rules).
const HOTKEY_MODS: [u16; 3] = [RCTRL, LALT, RSHIFT];

/// 31 plain typing keys completely disjoint from Seam hotkeys (`0`-`9`, `[`, `]`, `` ` ``, `Esc`)
/// and from the shortcut chords we generate below, so every typed key in a burst is uniquely
/// identifiable and never translated when no modifiers are held.
const TYPING_POOL: [u16; 31] = [
    hid::KEY_B,
    hid::KEY_D,
    hid::KEY_G,
    hid::KEY_H,
    hid::KEY_I,
    hid::KEY_J,
    hid::KEY_K,
    hid::KEY_M,
    hid::KEY_N,
    hid::KEY_O,
    hid::KEY_P,
    hid::KEY_U,
    hid::KEY_Y,
    hid::KEY_MINUS,
    hid::KEY_EQUAL,
    hid::KEY_SEMICOLON,
    hid::KEY_QUOTE,
    hid::KEY_COMMA,
    hid::KEY_PERIOD,
    hid::KEY_SLASH,
    hid::KEY_KP_1,
    hid::KEY_KP_2,
    hid::KEY_KP_3,
    hid::KEY_KP_4,
    hid::KEY_KP_5,
    hid::KEY_KP_6,
    hid::KEY_KP_7,
    hid::KEY_KP_8,
    hid::KEY_KP_9,
    hid::KEY_KP_0,
    hid::KEY_KP_PLUS,
];

/// Subnet allocator kept disjoint from `connection_matrix` (which starts at 1).
static NEXT_STRESS_NET: AtomicU8 = AtomicU8::new(0);
static NEXT_HOST_NET: AtomicU8 = AtomicU8::new(0);

fn next_stress_net() -> u8 {
    // 150..=249: 100 distinct relay subnets never overlapping connection_matrix's 1..=149.
    150 + (NEXT_STRESS_NET.fetch_add(1, Ordering::Relaxed) % 100)
}

fn next_host_net() -> u8 {
    1 + (NEXT_HOST_NET.fetch_add(1, Ordering::Relaxed) % 245)
}

fn free_port(ip: Ipv4Addr) -> u16 {
    for _ in 0..64 {
        let tcp = std::net::TcpListener::bind((ip, 0)).expect("bind free tcp port");
        let port = tcp.local_addr().unwrap().port();
        // Verify UDP is also bindable on the same port (Windows Hyper-V can exclude UDP ranges).
        if std::net::UdpSocket::bind((ip, port)).is_ok() {
            return port;
        }
    }
    std::net::TcpListener::bind((ip, 0))
        .expect("bind free port")
        .local_addr()
        .unwrap()
        .port()
}

// ---------------------------------------------------------------------------
// Deterministic SplitMix64 PRNG
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_add(0x9E37_79B9_7F4A_7C15))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, n: usize) -> usize {
        debug_assert!(n > 0);
        (self.next_u64() as usize) % n
    }

    fn range_u16(&mut self, lo: u16, hi_incl: u16) -> u16 {
        lo + (self.next_u64() as u16) % (hi_incl - lo + 1)
    }

    fn chance(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }

    fn choose<T: Copy>(&mut self, items: &[T]) -> T {
        items[self.range(items.len())]
    }
}

// ---------------------------------------------------------------------------
// Script model (explicit, Debug, Clone, shrinkable)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimingMode {
    /// Short peer_timeout (600 ms) for dense rapid fault/reconnect churn.
    Fast,
    /// Real product defaults (ping 250 ms, peer_timeout 4 s, fallback 2 s).
    Product,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinkMode {
    /// Direct loopback, clean link.
    Clean,
    /// Direct loopback with `LinkShape::Delayed(ms)` and optional UDP loss/reorder.
    Delayed { delay_ms: u64, udp_drop_pct: u8, udp_reorder: usize },
    /// Direct loopback with `LinkShape::Bursts`.
    Bursts,
    /// Real `FaultLink` TCP+UDP relay between every pair of hosts (Windows only).
    FaultRelay,
}

#[derive(Debug, Clone)]
struct ScriptConfig {
    seed: u64,
    hosts: usize,
    oses: Vec<Os>,
    models: Vec<OsPointerModel>,
    combine_devices: bool,
    modifier_layout: ModifierLayout,
    initial_translation: Vec<bool>,
    timing: TimingMode,
    link_mode: LinkMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MoveKind {
    CrossRight,
    CrossLeft,
    FastThereAndBack { dir_right: bool },
    CornerDiagonal { dir_right: bool },
    WiggleEdge { dir_right: bool },
    DragAcross { dir_right: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShortcutKind {
    Copy,            // Cmd+C (Mac) / Ctrl+C (Win)
    AppSwitcherHeld, // Cmd+Tab (Mac) / Alt+Tab (Win) + extra Tab/Shift+Tab
    WordLeft,        // Opt+Left (Mac) / Ctrl+Left (Win)
    LineEnd,         // Cmd+Right (Mac) / End (Win)
    WinTapSpotlight, // LGUI tap alone
    AltGrChar,       // RALT + E (must never translate)
    CloseApp,        // Cmd+Q (Mac) / Alt+F4 (Win)
    LockShortcut,    // Ctrl+Cmd+Q (Mac) -> LockScreen on Win
    Screenshot,      // Cmd+Shift+4 (Mac)
    ForceQuit,       // Ctrl+Shift+Esc (Win)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumpTarget {
    Slot(usize), // 1..=4 (4 is always missing in 2/3-host spaces)
    Next,
    Previous,
    Back,
}

impl JumpTarget {
    fn key(self) -> u16 {
        match self {
            Self::Slot(n) => hid::KEY_1 + (n.saturating_sub(1)) as u16,
            Self::Next => hid::KEY_RIGHT_BRACKET,
            Self::Previous => hid::KEY_LEFT_BRACKET,
            Self::Back => hid::KEY_GRAVE,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpaceOptChange {
    ModifierLayout(ModifierLayout),
    CombineDevices(bool),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AvailChange {
    Sleep(bool),
    Lock(bool),
    RejectNextEntry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetFault {
    Clear,
    Silence,
    OneWayAtoB,
    OneWayBtoA,
    TcpStall,
    UdpBlock,
    UdpDupReorder,
    RadioAwdl,
    Reset,
    MoveAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MonitorConfig {
    Single1440,
    Dual1440Plus1280,
    Single1280Scaled,
}

#[derive(Debug, Clone)]
enum Action {
    /// Clean-link position-checked gesture (uses Reference wide-desktop model when clean & canonical).
    CleanMove {
        driver: usize,
        hand: BenchHand,
        kind: MoveKind,
    },
    /// Free relative pointer stroke (may happen during faults, drags, shortcuts, Stay here).
    Move {
        driver: usize,
        dx: i16,
        dy: i16,
        steps: u8,
        step_ms: u8,
    },
    /// Press or release a mouse button.
    MouseButton {
        host: usize,
        button: Button,
        down: bool,
    },
    /// Press or release a single key or modifier.
    KeyEdge {
        host: usize,
        usage: u16,
        down: bool,
    },
    /// Type a burst of unique tracked typing keys.
    TypeBurst {
        host: usize,
        count: u8,
        hold_ms: u8,
        gap_ms: u8,
    },
    /// Execute a real shortcut chord, optionally leaving its primary modifier held.
    Shortcut {
        host: usize,
        chord: ShortcutKind,
        leave_modifier_held: bool,
    },
    /// Press a Seam jump hotkey (`Ctrl+Alt+Shift+...`).
    JumpHotkey {
        host: usize,
        target: JumpTarget,
        repeat: u8,
    },
    /// Press a jump hotkey right in the middle of a fast border-crossing stroke.
    RaceJumpAndCross {
        driver: usize,
        jumper: usize,
        dir_right: bool,
        target: JumpTarget,
    },
    /// Two different keyboards press jump hotkeys nearly simultaneously (race!).
    TwoKeyboardJumpRace {
        host_a: usize,
        target_a: JumpTarget,
        host_b: usize,
        target_b: JumpTarget,
    },
    /// Jump to another computer and Back on a clean link, verifying exact landing position.
    JumpAndBackCheck {
        host: usize,
        target_slot: usize,
    },
    /// Turn "Stay here" on or off (via hotkey or engine API).
    StayToggle {
        host: usize,
        via_hotkey: bool,
        set_on: bool,
    },
    /// Push hard against edges while Stay here may be active.
    PushPinnedEdges {
        driver: usize,
        fast: bool,
    },
    /// Toggle "By meaning" (`shortcut_translation`) on `host` mid-use.
    ToggleTranslation {
        host: usize,
        on: bool,
    },
    /// Change a replicated Space option (`modifier_layout` or `combine_devices`).
    ChangeSpaceOption {
        host: usize,
        change: SpaceOptChange,
    },
    /// Simulate an external clipboard copy on `host`.
    ClipboardCopy {
        host: usize,
        tag: u32,
    },
    /// Trigger emergency release on `host` (must return control within 200 ms).
    EmergencyRelease {
        host: usize,
        physical_chord: bool,
    },
    /// Put `host` to sleep/wake, lock/unlock, or refuse next entry.
    HostAvailability {
        host: usize,
        change: AvailChange,
    },
    /// Inject or clear a network fault on link `(a, b)` (no-op if not `FaultRelay`).
    LinkFault {
        a: usize,
        b: usize,
        fault: NetFault,
    },
    /// Wait `ms` milliseconds.
    Wait {
        ms: u16,
    },
    /// A non-owner computer leaves (shutdown or `leave_space`) and returns.
    ComputerLeaveAndReturn {
        host: usize,
        leave_space: bool,
        downtime_ms: u16,
        jump_while_away: bool,
    },
    /// Change `host`'s attached monitors (dock/undock/resize).
    MonitorChange {
        host: usize,
        config: MonitorConfig,
    },
    /// Release all keys and buttons currently held by any hand.
    ReleaseAllHands,
}

#[derive(Debug, Clone)]
struct Script {
    config: ScriptConfig,
    actions: Vec<Action>,
}

// ---------------------------------------------------------------------------
// Script generator
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
enum ScriptProfile {
    /// Clean / delayed link: heavy focus on exact movement, fast there-and-back, shortcuts, jumps,
    /// Stay here, monitor changes, clipboard, emergency release.
    Clean,
    /// FaultRelay with Fast timing: dense silence/stall/UDP/reset/move/leave/return + everything.
    FastFault,
    /// FaultRelay with Product timing: real 1s held-key guard, 2s UDP fallback, 4s timeout, 6s TCP stall.
    ProductFault,
}

fn generate_script(seed: u64, profile_override: Option<ScriptProfile>) -> Script {
    let mut rng = Rng::new(seed);
    let profile = profile_override.unwrap_or_else(|| {
        if !cfg!(windows) {
            ScriptProfile::Clean
        } else {
            match rng.range(10) {
                0..=3 => ScriptProfile::Clean,
                4..=7 => ScriptProfile::FastFault,
                _ => ScriptProfile::ProductFault,
            }
        }
    });

    let hosts = if rng.chance(1, 2) { 2 } else { 3 };
    // Bias towards mixed Windows + macOS so shortcut translation actually translates.
    let oses: Vec<Os> = match (hosts, rng.range(5)) {
        (2, 0) => vec![Os::Windows, Os::MacOs],
        (2, 1) => vec![Os::MacOs, Os::Windows],
        (2, 2) => vec![Os::Windows, Os::MacOs],
        (2, 3) => vec![Os::MacOs, Os::Windows],
        (2, _) => vec![Os::Windows, Os::Windows],
        (3, 0) => vec![Os::Windows, Os::MacOs, Os::Windows],
        (3, 1) => vec![Os::MacOs, Os::Windows, Os::MacOs],
        (3, 2) => vec![Os::Windows, Os::Windows, Os::MacOs],
        (3, 3) => vec![Os::MacOs, Os::MacOs, Os::Windows],
        _ => vec![Os::Windows, Os::MacOs, Os::Windows],
    };
    let models: Vec<OsPointerModel> = oses
        .iter()
        .map(|os| match os {
            Os::MacOs => OsPointerModel::MacOs {
                warp: if rng.chance(4, 5) { MacWarp::JumpInNextEvent } else { MacWarp::NoJump },
                filter: MacFilter::Current,
            },
            Os::Windows => OsPointerModel::Windows { stale_sample: rng.chance(1, 2) },
        })
        .collect();
    let combine_devices = rng.chance(3, 5);
    let modifier_layout = rng.choose(&[
        ModifierLayout::Positional,
        ModifierLayout::CtrlCmdSwap,
        ModifierLayout::None,
    ]);
    let initial_translation: Vec<bool> = (0..hosts).map(|_| rng.chance(3, 5)).collect();

    let (timing, link_mode) = match profile {
        ScriptProfile::Clean => {
            let mode = match rng.range(4) {
                0 | 1 => LinkMode::Clean,
                2 => LinkMode::Delayed {
                    delay_ms: rng.range_u16(8, 22) as u64,
                    udp_drop_pct: if rng.chance(1, 2) { 0 } else { 10 },
                    udp_reorder: if rng.chance(1, 2) { 0 } else { 3 },
                },
                _ => LinkMode::Bursts,
            };
            (TimingMode::Fast, mode)
        }
        ScriptProfile::FastFault => (
            TimingMode::Fast,
            if cfg!(windows) { LinkMode::FaultRelay } else { LinkMode::Bursts },
        ),
        ScriptProfile::ProductFault => (
            TimingMode::Product,
            if cfg!(windows) { LinkMode::FaultRelay } else { LinkMode::Bursts },
        ),
    };

    let config = ScriptConfig {
        seed,
        hosts,
        oses,
        models,
        combine_devices,
        modifier_layout,
        initial_translation,
        timing,
        link_mode,
    };

    let action_count = match profile {
        ScriptProfile::Clean => rng.range_u16(35, 65) as usize,
        ScriptProfile::FastFault => rng.range_u16(40, 70) as usize,
        ScriptProfile::ProductFault => rng.range_u16(25, 45) as usize,
    };

    let mut actions = Vec::with_capacity(action_count + 8);
    let mut clip_tag = 1u32;
    let mut active_faults = false;
    let mut asleep_hosts = vec![false; hosts];
    let mut locked_hosts = vec![false; hosts];

    // All non-modifier keys we may press/hold individually.
    let holdable_keys = [
        LSHIFT,
        LCTRL,
        LALT,
        LGUI,
        RALT,
        hid::KEY_A,
        hid::KEY_C,
        hid::KEY_TAB,
        hid::KEY_SPACE,
    ];
    let mut held_keys: Vec<BTreeSet<u16>> = vec![BTreeSet::new(); hosts];
    let mut held_btns: Vec<BTreeSet<Button>> = vec![BTreeSet::new(); hosts];

    for step in 0..action_count {
        // Warm up ~2/3 of scripts with 1-2 clean-link verified checks (movement, jump-and-back,
        // or typing) before the first fault/sleep/monitor change so every long run exercises both
        // exact-position/jump-back invariants and full mixed chaos.
        if step < 2 && rng.chance(2, 3) {
            match rng.range(3) {
                0 => {
                    let driver = if combine_devices { rng.range(hosts) } else { 0 };
                    let hand = rng.choose(&[BenchHand::Mouse125, BenchHand::Mouse1000, BenchHand::Trackpad]);
                    let dir_right = rng.chance(1, 2);
                    let kind = match rng.range(6) {
                        0 => MoveKind::CrossRight,
                        1 => MoveKind::CrossLeft,
                        2 | 3 => MoveKind::FastThereAndBack { dir_right },
                        4 => MoveKind::CornerDiagonal { dir_right },
                        _ => {
                            if rng.chance(1, 2) {
                                MoveKind::DragAcross { dir_right }
                            } else {
                                MoveKind::WiggleEdge { dir_right }
                            }
                        }
                    };
                    actions.push(Action::CleanMove { driver, hand, kind });
                    continue;
                }
                1 => {
                    let host = rng.range(hosts);
                    let target_slot = 1 + ((host + 1 + rng.range(hosts - 1)) % hosts);
                    actions.push(Action::JumpAndBackCheck { host, target_slot });
                    continue;
                }
                _ => {
                    let host = rng.range(hosts);
                    let count = rng.range_u16(4, 10) as u8;
                    let hold_ms = rng.range_u16(4, 12) as u8;
                    let gap_ms = rng.range_u16(4, 12) as u8;
                    actions.push(Action::TypeBurst { host, count, hold_ms, gap_ms });
                    continue;
                }
            }
        }
        // Periodically clear faults/sleeps so the script mixes clean & faulty segments cleanly.
        if active_faults && step % 7 == 0 {
            for a in 0..hosts {
                for b in a + 1..hosts {
                    actions.push(Action::LinkFault { a, b, fault: NetFault::Clear });
                }
            }
            active_faults = false;
            actions.push(Action::Wait {
                ms: if timing == TimingMode::Product { 600 } else { 250 },
            });
            continue;
        }

        let roll = rng.range(100);
        match roll {
            // 0..14: Clean verified movement / fast there-and-back / drags across borders
            0..=14 => {
                let driver = rng.range(hosts);
                let hand = rng.choose(&[BenchHand::Mouse125, BenchHand::Mouse1000, BenchHand::Trackpad]);
                let dir_right = rng.chance(1, 2);
                let kind = match rng.range(6) {
                    0 => MoveKind::CrossRight,
                    1 => MoveKind::CrossLeft,
                    2 | 3 => MoveKind::FastThereAndBack { dir_right },
                    4 => MoveKind::CornerDiagonal { dir_right },
                    _ => {
                        if rng.chance(1, 2) {
                            MoveKind::DragAcross { dir_right }
                        } else {
                            MoveKind::WiggleEdge { dir_right }
                        }
                    }
                };
                actions.push(Action::CleanMove { driver, hand, kind });
            }
            // 15..22: Free movement (works during faults, drags, held shortcuts, Stay here)
            15..=22 => {
                let driver = rng.range(hosts);
                let dx = (rng.range_u16(0, 1600) as i16) - 800;
                let dy = (rng.range_u16(0, 400) as i16) - 200;
                let steps = rng.range_u16(2, 12) as u8;
                let step_ms = rng.range_u16(1, 6) as u8;
                actions.push(Action::Move { driver, dx, dy, steps, step_ms });
            }
            // 23..29: Mouse button press / release (drags, including mid-jump / mid-fault)
            23..=29 => {
                let host = rng.range(hosts);
                let button = if rng.chance(4, 5) { Button::Left } else { Button::Right };
                let down = !held_btns[host].contains(&button);
                if down {
                    held_btns[host].insert(button);
                } else {
                    held_btns[host].remove(&button);
                }
                actions.push(Action::MouseButton { host, button, down });
            }
            // 30..37: Held keys & modifiers
            30..=37 => {
                let host = rng.range(hosts);
                let usage = rng.choose(&holdable_keys);
                let down = !held_keys[host].contains(&usage);
                if down {
                    held_keys[host].insert(usage);
                } else {
                    held_keys[host].remove(&usage);
                }
                actions.push(Action::KeyEdge { host, usage, down });
            }
            // 38..48: Typing burst (order / no-dup / no-wrong-host / zero-clean-loss check)
            38..=48 => {
                let host = rng.range(hosts);
                let count = rng.range_u16(3, 10) as u8;
                let hold_ms = rng.range_u16(4, 15) as u8;
                let gap_ms = rng.range_u16(4, 15) as u8;
                actions.push(Action::TypeBurst { host, count, hold_ms, gap_ms });
            }
            // 49..58: Translated shortcut chord (often leaving modifier held!)
            49..=58 => {
                let host = rng.range(hosts);
                let chord = rng.choose(&[
                    ShortcutKind::Copy,
                    ShortcutKind::AppSwitcherHeld,
                    ShortcutKind::WordLeft,
                    ShortcutKind::LineEnd,
                    ShortcutKind::WinTapSpotlight,
                    ShortcutKind::AltGrChar,
                    ShortcutKind::CloseApp,
                    ShortcutKind::LockShortcut,
                    ShortcutKind::Screenshot,
                    ShortcutKind::ForceQuit,
                ]);
                let leave_modifier_held = rng.chance(2, 5);
                actions.push(Action::Shortcut { host, chord, leave_modifier_held });
            }
            // 59..68: Jump keys (valid, missing slot 4, sleeping, busy, repeated, racing crossing)
            59..=68 => {
                let host = rng.range(hosts);
                let target = match rng.range(7) {
                    0 => JumpTarget::Slot(1),
                    1 => JumpTarget::Slot(2),
                    2 => JumpTarget::Slot(3), // missing in 2-host space!
                    3 => JumpTarget::Slot(4), // always missing!
                    4 => JumpTarget::Next,
                    5 => JumpTarget::Previous,
                    _ => JumpTarget::Back,
                };
                match rng.range(5) {
                    0 => {
                        let driver = rng.range(hosts);
                        actions.push(Action::RaceJumpAndCross {
                            driver,
                            jumper: host,
                            dir_right: rng.chance(1, 2),
                            target,
                        });
                    }
                    1 => {
                        let host_b = (host + 1) % hosts;
                        let target_b = JumpTarget::Slot(1 + rng.range(hosts));
                        actions.push(Action::TwoKeyboardJumpRace {
                            host_a: host,
                            target_a: target,
                            host_b,
                            target_b,
                        });
                    }
                    2 => {
                        let target_slot = 1 + rng.range(hosts);
                        actions.push(Action::JumpAndBackCheck { host, target_slot });
                    }
                    _ => {
                        let repeat = if rng.chance(1, 3) { rng.range_u16(2, 4) as u8 } else { 1 };
                        actions.push(Action::JumpHotkey { host, target, repeat });
                    }
                }
            }
            // 69..75: Stay here on/off (on either side, hotkey or API) + push against pinned edges
            69..=75 => {
                let host = rng.range(hosts);
                let via_hotkey = rng.chance(1, 2);
                let set_on = rng.chance(3, 5);
                actions.push(Action::StayToggle { host, via_hotkey, set_on });
                if set_on || via_hotkey {
                    actions.push(Action::PushPinnedEdges {
                        driver: rng.range(hosts),
                        fast: rng.chance(1, 2),
                    });
                }
            }
            // 76..80: Toggle "By meaning" or Space options mid-use
            76..=80 => {
                let host = rng.range(hosts);
                if rng.chance(3, 4) {
                    actions.push(Action::ToggleTranslation { host, on: rng.chance(1, 2) });
                } else {
                    let change = if rng.chance(2, 3) {
                        SpaceOptChange::ModifierLayout(rng.choose(&[
                            ModifierLayout::Positional,
                            ModifierLayout::CtrlCmdSwap,
                            ModifierLayout::None,
                        ]))
                    } else {
                        SpaceOptChange::CombineDevices(rng.chance(1, 2))
                    };
                    actions.push(Action::ChangeSpaceOption { host, change });
                }
            }
            // 81..83: Clipboard copy
            81..=83 => {
                let host = rng.range(hosts);
                actions.push(Action::ClipboardCopy { host, tag: clip_tag });
                clip_tag += 1;
            }
            // 84..87: Emergency release at any moment!
            84..=87 => {
                let host = rng.range(hosts);
                actions.push(Action::EmergencyRelease {
                    host,
                    physical_chord: rng.chance(1, 2),
                });
            }
            // 88..91: Sleep / lock / reject_next_entry (followed by jump attempt or wake)
            88..=91 => {
                let host = rng.range(hosts);
                match rng.range(3) {
                    0 => {
                        let next = !asleep_hosts[host];
                        // Never put ALL hosts asleep at once.
                        if !next || asleep_hosts.iter().filter(|&&a| a).count() + 1 < hosts {
                            asleep_hosts[host] = next;
                            actions.push(Action::HostAvailability {
                                host,
                                change: AvailChange::Sleep(next),
                            });
                            if next {
                                // Immediately try jumping to the sleeping computer!
                                let jumper = (host + 1) % hosts;
                                actions.push(Action::JumpHotkey {
                                    host: jumper,
                                    target: JumpTarget::Slot(host + 1),
                                    repeat: 1,
                                });
                            }
                        }
                    }
                    1 => {
                        let next = !locked_hosts[host];
                        locked_hosts[host] = next;
                        actions.push(Action::HostAvailability {
                            host,
                            change: AvailChange::Lock(next),
                        });
                    }
                    _ => {
                        actions.push(Action::HostAvailability {
                            host,
                            change: AvailChange::RejectNextEntry,
                        });
                    }
                }
            }
            // 92..95: Network fault on FaultRelay
            92..=95 if link_mode == LinkMode::FaultRelay => {
                let a = rng.range(hosts);
                let mut b = rng.range(hosts - 1);
                if b >= a {
                    b += 1;
                }
                let (lo, hi) = (a.min(b), a.max(b));
                let fault = rng.choose(&[
                    NetFault::Silence,
                    NetFault::OneWayAtoB,
                    NetFault::OneWayBtoA,
                    NetFault::TcpStall,
                    NetFault::UdpBlock,
                    NetFault::UdpDupReorder,
                    NetFault::RadioAwdl,
                    NetFault::Reset,
                    NetFault::MoveAddress,
                ]);
                actions.push(Action::LinkFault { a: lo, b: hi, fault });
                active_faults = !matches!(fault, NetFault::Reset | NetFault::MoveAddress);
                let wait_ms = match (timing, fault) {
                    (TimingMode::Fast, NetFault::Silence | NetFault::OneWayAtoB | NetFault::OneWayBtoA) => {
                        // Mix short (rides out) and long (drops link at 600ms).
                        if rng.chance(1, 2) { rng.range_u16(200, 350) } else { rng.range_u16(750, 950) }
                    }
                    (TimingMode::Fast, NetFault::TcpStall) => {
                        if rng.chance(1, 2) { 300 } else { 1_100 }
                    }
                    (TimingMode::Product, NetFault::Silence | NetFault::OneWayAtoB | NetFault::OneWayBtoA) => {
                        // Mix 1.3s (held-key guard fires, link survives) and 4.4s (link drops).
                        if rng.chance(2, 3) { 1_300 } else { 4_400 }
                    }
                    (TimingMode::Product, NetFault::TcpStall) => {
                        if rng.chance(1, 2) { 1_400 } else { 6_400 }
                    }
                    (_, NetFault::UdpBlock) => {
                        if timing == TimingMode::Product { 2_300 } else { 1_000 }
                    }
                    (_, NetFault::RadioAwdl) => 600,
                    _ => 120,
                };
                actions.push(Action::Wait { ms: wait_ms });
            }
            // 96..97: Computer leaves and comes back (restart or leave_space+rejoin)
            96..=97 => {
                let host = 1 + rng.range(hosts - 1);
                actions.push(Action::ComputerLeaveAndReturn {
                    host,
                    leave_space: rng.chance(1, 3),
                    downtime_ms: rng.range_u16(150, 450),
                    jump_while_away: rng.chance(3, 4),
                });
            }
            // 98: Monitor change
            98 => {
                let host = rng.range(hosts);
                let config = rng.choose(&[
                    MonitorConfig::Single1440,
                    MonitorConfig::Dual1440Plus1280,
                    MonitorConfig::Single1280Scaled,
                ]);
                actions.push(Action::MonitorChange { host, config });
            }
            // 99 (or fallback): Release all hands checkpoint
            _ => {
                for set in &mut held_keys {
                    set.clear();
                }
                for set in &mut held_btns {
                    set.clear();
                }
                actions.push(Action::ReleaseAllHands);
            }
        }
    }

    Script { config, actions }
}

// ---------------------------------------------------------------------------
// Rig & execution state
// ---------------------------------------------------------------------------

struct StressHost {
    id: Uuid,
    os: Os,
    model: OsPointerModel,
    mock: MockHandle,
    engine: Engine,
    dir: PathBuf,
    addr: SocketAddr,
    /// Events emitted locally that Seam did NOT swallow (so the host's own OS received them).
    local_keys: Vec<(Instant, u16, bool)>,
    local_buttons: Vec<(Instant, Button, bool)>,
    /// Keys/buttons currently physically held down by this computer's simulated hand.
    hand_keys: BTreeSet<u16>,
    hand_buttons: BTreeSet<Button>,
    /// Modifiers that were already held before a sleep/lock/entry_refused `detach_input()`
    /// intentionally cleared `observed_modifiers`/`held_modifiers` (per FEATURES_JUMP_STAY.md).
    forgotten_mods: BTreeSet<u16>,
    /// Whether this computer may legitimately stay ungrabbed (`independent`) while another holds
    /// focus (after emergency release, sleep/wake, restart, or link-drop focus repair).
    may_be_independent: bool,
    emergency_locked: bool,
    asleep: bool,
    locked: bool,
    reject_armed: bool,
    /// Set if the host slept or restarted while a local key/button was physically held (so the
    /// local OS state could drop a release across sleep/restart).
    dropped_local_state: bool,
    /// Remembered cursor pos when leaving via jump, if displays haven't changed.
    displays_config: MonitorConfig,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Seen {
    epoch: u64,
    grabbed: bool,
    active: Uuid,
    cursor: (u32, f64, f64),
}

struct StressRig {
    config: ScriptConfig,
    space_code: String,
    hosts: Vec<StressHost>,
    /// When `FaultRelay`: `(dialler_idx, dialled_idx, link)` where dialler is A and dialled is B.
    links: Vec<(usize, usize, FaultLink)>,
    /// Latest live address of dialled host `b` as seen from dialler `a`, after any `MoveAddress`.
    moved_addrs: HashMap<(usize, usize), SocketAddr>,
    /// Which links currently have a non-clear fault.
    active_faults: BTreeSet<(usize, usize)>,
    /// When a link was last broken or repaired, or a computer restarted. The computers may notice
    /// it only later, also when the link is up again.
    last_break: Option<Instant>,
    /// True while all hosts have single 1440x900 side-by-side layout at gx = i * 1440.
    canonical_layout: bool,
    /// Current Stay-here host if we verified it is pinned and shouldn't be crossed.
    pinned_host: Option<usize>,
    /// The modifier layout changed while a hand held a modifier: from then on two keys of that
    /// hand can be the same key on another computer, pressed twice there and let go once.
    remapped_while_held: bool,
    /// When each key was last typed for real, not as a hotkey: it may still be on its way.
    typed: HashMap<u16, Instant>,
    /// Next index into `TYPING_POOL`.
    typing_cursor: usize,
    /// Total clipboard copies triggered.
    clipboard_copies: usize,
    /// Jitter PRNG cell (reusing `crossing_bench::jitter`).
    dice: Cell<u64>,
    /// Count of known `report_in_handover` races encountered.
    handover_races: usize,
    /// Counters proving each invariant actually exercised during the run.
    clean_moves_checked: usize,
    clean_typing_checked: usize,
    stay_pushes_checked: usize,
    emergency_checks: usize,
    jump_back_checks: usize,
    /// Non-fatal diagnostic trace for failure reports.
    trace: Vec<String>,
    start_time: Instant,
}

fn displays_for(host_idx: usize, cfg: MonitorConfig) -> Vec<DisplayInfo> {
    let primary_id = host_idx as u32 + 1;
    match cfg {
        MonitorConfig::Single1440 => vec![display(primary_id, 1440, 900)],
        MonitorConfig::Dual1440Plus1280 => vec![
            display(primary_id, 1440, 900),
            DisplayInfo {
                id: 100 + primary_id,
                name: format!("Extra {primary_id}"),
                local_x: 1440,
                local_y: 0,
                width: 1280,
                height: 720,
                scale: 1.0,
                primary: false,
            },
        ],
        MonitorConfig::Single1280Scaled => vec![DisplayInfo {
            id: primary_id,
            name: format!("Scaled {primary_id}"),
            local_x: 0,
            local_y: 0,
            width: 1280,
            height: 800,
            scale: 2.0,
            primary: true,
        }],
    }
}

impl StressRig {
    fn start(cfg: &ScriptConfig) -> Result<Self, String> {
        let n = cfg.hosts;
        let own = next_host_net();
        let use_relay = cfg.link_mode == LinkMode::FaultRelay && cfg!(windows);

        let ips: Vec<Ipv4Addr> = (0..n)
            .map(|i| {
                if use_relay {
                    Ipv4Addr::new(127, 79, own, i as u8 + 1)
                } else {
                    Ipv4Addr::LOCALHOST
                }
            })
            .collect();

        // Allocate ports that are free on host IPs (and on relay faces if using FaultLink).
        let mut relay_nets = Vec::new();
        if use_relay {
            for _ in 0..(n * (n - 1) / 2) {
                relay_nets.push(next_stress_net());
            }
        }
        let ports: Vec<u16> = (0..n)
            .map(|i| if use_relay { free_port(ips[i]) } else { 0 })
            .collect();
        let addr = |i: usize| SocketAddr::new(IpAddr::V4(ips[i]), ports[i]);

        let mut links = Vec::new();
        if use_relay {
            let mut net_iter = relay_nets.into_iter();
            for lo in 0..n {
                for hi in lo + 1..n {
                    // hi has lower HostId so hi dials lo: hi is side A, lo is side B
                    // (so `move_b` moves the dialled computer lo).
                    let net = net_iter.next().unwrap();
                    links.push((hi, lo, FaultLink::start(addr(hi), addr(lo), net)));
                }
            }
        }

        let shape = match cfg.link_mode {
            LinkMode::Delayed { delay_ms, .. } => {
                Some(LinkShape::Delayed(Duration::from_millis(delay_ms)))
            }
            LinkMode::Bursts => Some(LinkShape::Bursts(Instant::now() - Duration::from_millis(300))),
            LinkMode::Clean | LinkMode::FaultRelay => None,
        };

        let mut hosts = Vec::with_capacity(n);
        for i in 0..n {
            // Host 0 (Space owner) gets highest HostId so hi always dials lo.
            let id = Uuid::from_u128(0x57E5_0000 + (cfg.seed as u128) * 16 + (n - i) as u128);
            let dir = temp_config_dir(&format!("stress-{}-{i}", cfg.seed));
            let (mock, backend) =
                MockPlatform::with_os(cfg.oses[i], displays_for(i, MonitorConfig::Single1440));
            mock.set_os_pointer_model(cfg.models[i]);
            mock.set_cursor_pos(i as u32 + 1, W / 2.0, H / 2.0);

            let opts = Self::engine_opts(cfg, id, i, addr(i), shape);
            let engine = Engine::start_with_backend(dir.clone(), backend, opts)
                .map_err(|e| format!("start host {i}: {e}"))?;
            let actual_addr = engine.listen_addr().unwrap_or_else(|| addr(i));
            hosts.push(StressHost {
                id,
                os: cfg.oses[i],
                model: cfg.models[i],
                mock,
                engine,
                dir,
                addr: actual_addr,
                local_keys: Vec::new(),
                local_buttons: Vec::new(),
                hand_keys: BTreeSet::new(),
                hand_buttons: BTreeSet::new(),
                forgotten_mods: BTreeSet::new(),
                may_be_independent: false,
                emergency_locked: false,
                asleep: false,
                locked: false,
                reject_armed: false,
                dropped_local_state: false,
                displays_config: MonitorConfig::Single1440,
            });
        }

        // Apply initial Space options on owner before creating Space so joiners inherit them.
        {
            let mut opts = hosts[0].engine.snapshot().options;
            opts.combine_devices = cfg.combine_devices;
            opts.modifier_layout = cfg.modifier_layout;
            opts.shortcut_translation = cfg.initial_translation[0];
            hosts[0].engine.set_options(opts);
        }

        let code = hosts[0]
            .engine
            .create_space("Stress", None)
            .map_err(|e| format!("create_space: {e}"))?;

        let mut rig = Self {
            config: cfg.clone(),
            space_code: code.clone(),
            hosts,
            links,
            moved_addrs: HashMap::new(),
            active_faults: BTreeSet::new(),
            last_break: None,
            canonical_layout: true,
            pinned_host: None,
            remapped_while_held: false,
            typed: HashMap::new(),
            typing_cursor: 0,
            clipboard_copies: 0,
            dice: Cell::new(cfg.seed ^ 0xA5A5_5A5A_1234_5678),
            handover_races: 0,
            clean_moves_checked: 0,
            clean_typing_checked: 0,
            stay_pushes_checked: 0,
            emergency_checks: 0,
            jump_back_checks: 0,
            trace: Vec::new(),
            start_time: Instant::now(),
        };

        // Join members through relay (or directly).
        for i in 1..n {
            let target_addr = rig.reach(i, 0);
            rig.hosts[i]
                .engine
                .join_space_at(&code, None, &[target_addr])
                .map_err(|e| format!("join host {i}: {e:?}"))?;
        }
        // Connect remaining pairs in 3-host Space (hi dials lo).
        for lo in 1..n {
            for hi in lo + 1..n {
                let target_addr = rig.reach(hi, lo);
                rig.hosts[hi]
                    .engine
                    .connect_manual(&target_addr.to_string())
                    .map_err(|e| format!("connect_manual {hi}->{lo}: {e}"))?;
            }
        }
        if !wait_until(Duration::from_secs(15), || rig.all_connected("udp")) {
            return Err("setup: hosts did not connect on udp within 15s".into());
        }
        // Announce every peer to its dialler (like mDNS does in real Spaces).
        for lo in 0..n {
            for hi in lo + 1..n {
                let target_addr = rig.reach(hi, lo);
                rig.hosts[hi]
                    .engine
                    .test_discover_peer(rig.hosts[lo].id, vec![target_addr]);
            }
        }
        // Apply per-host shortcut_translation on joiners.
        for i in 1..n {
            if cfg.initial_translation[i] {
                let mut opts = rig.hosts[i].engine.snapshot().options;
                opts.shortcut_translation = true;
                rig.hosts[i].engine.set_options(opts);
            }
        }

        rig.apply_canonical_layout()?;
        rig.settle_initial()?;
        // Clear setup-phase injected events so accounting starts clean.
        for h in &mut rig.hosts {
            h.mock.clear_injected();
            h.mock.take_os_swallowed();
        }
        Ok(rig)
    }

    fn engine_opts(
        cfg: &ScriptConfig,
        id: Uuid,
        idx: usize,
        bind_addr: SocketAddr,
        shape: Option<LinkShape>,
    ) -> EngineStartOptions {
        let mut opts = loopback_start_opts(id, &format!("Stress{idx}"));
        opts.bind_addr = Some(bind_addr);
        opts.inbound_link = shape;
        opts.permission_poll_interval = Duration::from_millis(120);
        match cfg.timing {
            TimingMode::Fast => {
                opts.ping_interval = Duration::from_millis(100);
                opts.peer_timeout = Duration::from_millis(600);
                opts.udp_fallback_timeout = Duration::from_millis(800);
            }
            TimingMode::Product => {
                opts.ping_interval = seam_net::DEFAULT_PING_INTERVAL;
                opts.peer_timeout = seam_net::DEFAULT_PEER_TIMEOUT;
                opts.udp_fallback_timeout = DEFAULT_UDP_FALLBACK_TIMEOUT;
            }
        }
        if let LinkMode::Delayed { udp_drop_pct, udp_reorder, .. } = cfg.link_mode {
            opts.udp_fault = UdpFaultConfig {
                block_udp: false,
                drop_percent: udp_drop_pct,
                reorder_depth: udp_reorder,
                seed: cfg.seed.wrapping_add(idx as u64 + 1),
                ..Default::default()
            };
        }
        opts
    }

    fn log(&mut self, msg: String) {
        let ms = self.start_time.elapsed().as_millis();
        self.trace.push(format!("[{ms:>6}ms] {msg}"));
    }

    fn link(&self, i: usize, j: usize) -> Option<(&FaultLink, bool)> {
        self.links.iter().find_map(|(a, b, link)| {
            ((*a, *b) == (i, j))
                .then_some((link, true))
                .or(((*a, *b) == (j, i)).then_some((link, false)))
        })
    }

    /// Address at which computer `from` reaches computer `to`.
    fn reach(&self, from: usize, to: usize) -> SocketAddr {
        if let Some((link, from_is_a)) = self.link(from, to) {
            if from_is_a {
                if let Some(&moved) = self.moved_addrs.get(&(from, to)) {
                    return moved;
                }
                link.toward_a()
            } else {
                link.toward_b()
            }
        } else {
            self.hosts[to]
                .engine
                .listen_addr()
                .unwrap_or(self.hosts[to].addr)
        }
    }

    fn apply_canonical_layout(&mut self) -> Result<(), String> {
        let placements: Vec<Placement> = self
            .hosts
            .iter()
            .enumerate()
            .map(|(i, h)| Placement {
                host: h.id,
                display_id: i as u32 + 1,
                gx: i as i32 * W as i32,
                gy: 0,
                w: W as u32,
                h: H as u32,
            })
            .collect();
        let mut target_ver = 0u64;
        let ok = wait_until(Duration::from_secs(5), || {
            let v = self.hosts[0].engine.snapshot().layout.version + 1;
            target_ver = v;
            self.hosts[0]
                .engine
                .set_layout(Layout::new(v, self.hosts[0].id, placements.clone()))
                .is_ok()
        });
        if !ok {
            return Err("setup: set_layout refused for 5s".into());
        }
        if !wait_until(Duration::from_secs(5), || {
            self.hosts
                .iter()
                .all(|h| h.engine.snapshot().layout.version >= target_ver)
        }) {
            return Err("setup: layout did not propagate to all hosts".into());
        }
        self.canonical_layout = true;
        Ok(())
    }

    fn all_connected(&self, transport: &str) -> bool {
        let others = self.hosts.len() - 1;
        self.hosts.iter().all(|h| {
            let snap = h.engine.snapshot();
            snap.peers
                .iter()
                .filter(|p| {
                    p.online
                        && (transport.is_empty()
                            || p.link.as_ref().is_some_and(|l| l.transport == transport))
                })
                .count()
                == others
        })
    }

    fn fingerprint(&self) -> Vec<Seen> {
        self.hosts
            .iter()
            .map(|h| Seen {
                epoch: h.engine.test_focus_epoch(),
                grabbed: h.mock.is_grabbed(),
                active: h.engine.snapshot().active_host,
                cursor: h.mock.cursor_pos(),
            })
            .collect()
    }

    fn quiet_duration(&self) -> Duration {
        match self.config.link_mode {
            LinkMode::Clean => Duration::from_millis(60),
            LinkMode::Delayed { .. } => Duration::from_millis(160),
            LinkMode::Bursts => Duration::from_millis(420),
            LinkMode::FaultRelay => Duration::from_millis(120),
        }
    }

    fn settle_initial(&self) -> Result<(usize, f64, f64), String> {
        self.settle_strict(Duration::from_secs(8))
    }

    /// Wait until focus, grabs, and cursors converge to one active host and stay quiet.
    fn settle_strict(&self, timeout: Duration) -> Result<(usize, f64, f64), String> {
        let deadline = Instant::now() + timeout;
        let quiet = self.quiet_duration();
        let mut last = self.fingerprint();
        let mut since = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(5));
            let now = self.fingerprint();
            let free_count = now.iter().filter(|s| !s.grabbed).count();
            let agreed = now.iter().all(|s| s.active == now[0].active);
            if now != last || free_count != 1 || !agreed {
                last = now;
                since = Instant::now();
            } else if since.elapsed() >= quiet {
                break;
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "expected 1 host showing cursor and agreement within {timeout:?}: {last:?}"
                ));
            }
        }
        let free: Vec<usize> = (0..self.hosts.len()).filter(|i| !last[*i].grabbed).collect();
        let [holder] = free[..] else {
            return Err(format!("expected 1 host showing cursor, got {free:?} (state={last:?})"));
        };
        let id = self.hosts[holder].id;
        for (i, s) in last.iter().enumerate() {
            if s.active != id {
                return Err(format!(
                    "host {i} disagrees on active_host: {:?} vs holder {holder} ({id})",
                    s.active
                ));
            }
            if i != holder && !self.hosts[i].mock.cursor_parked() {
                return Err(format!("host {i} is grabbed but cursor is not parked"));
            }
        }
        let (_, x, y) = last[holder].cursor;
        Ok((holder, x, y))
    }

    fn wait_quiet(&self, timeout: Duration) -> Result<Vec<Seen>, String> {
        let deadline = Instant::now() + timeout;
        let quiet = self.quiet_duration();
        let mut last = self.fingerprint();
        let mut since = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(5));
            let now = self.fingerprint();
            if now != last {
                last = now;
                since = Instant::now();
            } else if since.elapsed() >= quiet {
                return Ok(last);
            }
            if Instant::now() >= deadline {
                return Err(format!("never came to rest within {timeout:?}: {last:?}"));
            }
        }
    }

    fn host_idx(&self, id: Uuid) -> Option<usize> {
        self.hosts.iter().position(|h| h.id == id)
    }

    fn any_fault_or_sleep(&self) -> bool {
        !self.active_faults.is_empty()
            || self.hosts.iter().any(|h| h.asleep || h.locked)
            || !matches!(self.config.link_mode, LinkMode::Clean | LinkMode::FaultRelay)
    }

    fn any_independent(&self) -> bool {
        self.hosts.iter().any(|h| h.may_be_independent || h.emergency_locked)
    }

    /// Emit a key on `host`'s mock capture hook, updating local OS & hand state.
    fn emit_key(&mut self, host: usize, usage: u16, down: bool) -> bool {
        let now = Instant::now();
        let triggers_emergency = down
            && usage == hid::KEY_ESCAPE
            && (self.hosts[host].hand_keys.contains(&LCTRL) || self.hosts[host].hand_keys.contains(&RCTRL))
            && (self.hosts[host].hand_keys.contains(&LALT) || self.hosts[host].hand_keys.contains(&RALT))
            && (self.hosts[host].hand_keys.contains(&LSHIFT) || self.hosts[host].hand_keys.contains(&RSHIFT))
            && !self.host_is_input_blocked(host);
        let swallowed = self.hosts[host].mock.emit(CapturedEvent::Key { usage, down });
        if down {
            self.typed.insert(usage, now);
            self.hosts[host].hand_keys.insert(usage);
            // Seam does not see a key pressed while this computer's input is blocked, and a
            // refused entry (armed here, it comes with the next crossing) forgets what is held:
            // a hotkey with this modifier works again once it was let go and pressed again.
            if self.hosts[host].reject_armed || self.host_is_input_blocked(host) {
                self.hosts[host].forgotten_mods.insert(usage);
            } else {
                self.hosts[host].forgotten_mods.remove(&usage);
            }
        } else {
            self.hosts[host].hand_keys.remove(&usage);
            self.hosts[host].forgotten_mods.remove(&usage);
        }
        if !swallowed {
            self.hosts[host].local_keys.push((now, usage, down));
        }
        // With separate devices a key typed on another computer takes the cursor there.
        if down
            && swallowed
            && !seam_proto::keymap::is_modifier(usage)
            && self.pinned_host.is_some_and(|p| p != host)
            && !self.hosts[host].engine.snapshot().options.combine_devices
        {
            self.pinned_host = None;
        }
        if triggers_emergency && swallowed {
            self.hosts[host].may_be_independent = true;
            self.hosts[host].emergency_locked = true;
            self.pinned_host = None;
        }
        swallowed
    }

    /// Emit a mouse button on `host`'s mock capture hook, updating local OS & hand state.
    fn emit_button(&mut self, host: usize, button: Button, down: bool) -> bool {
        let now = Instant::now();
        let swallowed = self.hosts[host].mock.emit(CapturedEvent::Button { button, down });
        if down {
            self.hosts[host].hand_buttons.insert(button);
        } else {
            self.hosts[host].hand_buttons.remove(&button);
        }
        if !swallowed {
            self.hosts[host].local_buttons.push((now, button, down));
        }
        let combine_now = self.hosts[host].engine.snapshot().options.combine_devices;
        // With combine_devices off, pressing a button on a grabbed non-focus host triggers
        // `FocusTake`, taking focus home and ending any Stay-here pin by design.
        if down && swallowed && !combine_now && self.pinned_host.is_some_and(|p| p != host) {
            self.pinned_host = None;
        }
        // With combine_devices on, a local click on an ungrabbed, unlocked, non-blocked host
        // runs `call_devices()` (`focus.rs:734`), claiming focus for `host` (ending any Stay-here
        // pin on another host) and calling online, settled, non-emergency peers.
        if down
            && !swallowed
            && !self.hosts[host].locked
            && !self.hosts[host].asleep
            && !self.host_is_input_blocked(host)
            && combine_now
        {
            let snap_host = self.hosts[host].engine.snapshot();
            if self.pinned_host.is_some_and(|p| p != host) {
                self.pinned_host = None;
            }
            let host_id = self.hosts[host].id;
            for i in 0..self.hosts.len() {
                if i != host
                    && !self.hosts[i].emergency_locked
                    && !self.hosts[i].asleep
                    && !self.hosts[i].locked
                    && !self.host_is_input_blocked(i)
                    && self.active_faults.is_empty()
                {
                    let i_id = self.hosts[i].id;
                    let host_sees_i = snap_host.peers.iter().any(|p| {
                        p.id == i_id
                            && p.online
                            && p.input_status == seam_proto::InputAvailability::Available
                    });
                    let i_sees_host = self.hosts[i].engine.snapshot().peers.iter().any(|p| {
                        p.id == host_id
                            && p.online
                            && p.input_status == seam_proto::InputAvailability::Available
                    });
                    if host_sees_i && i_sees_host {
                        self.hosts[i].may_be_independent = false;
                    }
                }
            }
            self.hosts[host].emergency_locked = false;
            self.hosts[host].may_be_independent = false;
        }
        swallowed
    }

    /// What every computer believes about the cursor, for the message of a failure.
    fn beliefs(&self) -> String {
        self.hosts.iter().map(|h| h.engine.focus_report()).collect::<Vec<_>>().join("\n")
    }

    fn release_all_hands(&mut self) {
        for i in 0..self.hosts.len() {
            let keys: Vec<u16> = self.hosts[i].hand_keys.iter().copied().collect();
            for usage in keys {
                self.emit_key(i, usage, false);
            }
            let btns: Vec<Button> = self.hosts[i].hand_buttons.iter().copied().collect();
            for button in btns {
                self.emit_button(i, button, false);
            }
        }
    }

    /// Press a hotkey chord (`Ctrl+Alt+Shift+<key>`) on `host`, respecting already-held modifiers
    /// so we never emit duplicate physical presses of a modifier that the hand already holds.
    /// Returns `(swallowed, exact_mods_held)`.
    fn press_hotkey(&mut self, host: usize, key: u16) -> (bool, bool) {
        // Check if any modifier OUTSIDE Ctrl/Alt/Shift (like LGUI/RGUI or RALT on Windows) is held,
        // or if `key` itself is already held.
        let extra_mod = self.hosts[host].hand_keys.iter().any(|&u| {
            matches!(u, hid::KEY_LEFT_GUI | hid::KEY_RIGHT_GUI)
                || (self.hosts[host].os == Os::Windows && u == RALT)
        });
        let key_already_down = self.hosts[host].hand_keys.contains(&key);

        let mut added_mods = Vec::new();
        let mut had_forgotten_mod = false;
        for &m in &HOTKEY_MODS {
            let pair_held = match m {
                RCTRL => {
                    if self.hosts[host].forgotten_mods.contains(&LCTRL)
                        || self.hosts[host].forgotten_mods.contains(&RCTRL)
                    {
                        had_forgotten_mod = true;
                    }
                    self.hosts[host].hand_keys.contains(&LCTRL)
                        || self.hosts[host].hand_keys.contains(&RCTRL)
                }
                LALT => {
                    if self.hosts[host].forgotten_mods.contains(&LALT)
                        || (self.hosts[host].os == Os::MacOs
                            && self.hosts[host].forgotten_mods.contains(&RALT))
                    {
                        had_forgotten_mod = true;
                    }
                    self.hosts[host].hand_keys.contains(&LALT)
                        || (self.hosts[host].os == Os::MacOs
                            && self.hosts[host].hand_keys.contains(&RALT))
                }
                RSHIFT => {
                    if self.hosts[host].forgotten_mods.contains(&LSHIFT)
                        || self.hosts[host].forgotten_mods.contains(&RSHIFT)
                    {
                        had_forgotten_mod = true;
                    }
                    self.hosts[host].hand_keys.contains(&LSHIFT)
                        || self.hosts[host].hand_keys.contains(&RSHIFT)
                }
                _ => self.hosts[host].hand_keys.contains(&m),
            };
            if !pair_held {
                self.emit_key(host, m, true);
                added_mods.push(m);
            }
        }
        let swallowed = self.emit_key(host, key, true);
        if !key_already_down {
            self.emit_key(host, key, false);
        }
        for m in added_mods.into_iter().rev() {
            self.emit_key(host, m, false);
        }
        // With other modifiers held it may be no hotkey, and then the key was typed.
        let exact_mods = !extra_mod && !key_already_down && !had_forgotten_mod;
        if exact_mods && swallowed {
            self.typed.remove(&key);
        }
        (swallowed, exact_mods)
    }

    /// Whether no link can have been lost a moment ago: a lost link ends the pin, because the
    /// others must get the cursor back.
    fn links_held(&self) -> bool {
        self.all_connected("udp") && self.last_break.is_none_or(|at| at.elapsed() > Duration::from_secs(2))
    }

    /// The same key typed a moment ago (a digit of a shortcut) must arrive before a hotkey with
    /// it is tried, or it looks as if the hotkey had been typed.
    fn let_typed_arrive(&self, key: u16) {
        if let Some(at) = self.typed.get(&key) {
            std::thread::sleep(self.link_settle().saturating_sub(at.elapsed()));
        }
    }

    /// How long a message may take to be heard on every computer.
    fn link_settle(&self) -> Duration {
        Duration::from_millis(match self.config.link_mode {
            LinkMode::Clean => 80,
            LinkMode::Delayed { delay_ms, .. } => (delay_ms * 3 + 80).min(400),
            LinkMode::Bursts => 350,
            LinkMode::FaultRelay => 120,
        })
    }

    fn go_to(&mut self, driver: usize, target_host: usize, x: f64, y: f64) -> Result<(), String> {
        let glide = |mock: &MockHandle, dx: f64, dy: f64| {
            let steps = (dx.abs().max(dy.abs()) / 70.0).ceil().max(1.0) as usize;
            for _ in 0..steps {
                mock.hid(dx / steps as f64, dy / steps as f64);
                pace(Instant::now() + Duration::from_millis(2));
            }
        };
        for _ in 0..12 {
            let (at, cx, cy) = self.settle_strict(Duration::from_secs(4))?;
            let dx = (target_host as f64 - at as f64) * (W - 1.0) + x - cx;
            let dy = if at == target_host { y - cy } else { H / 2.0 - cy };
            if at == target_host && dx.abs() < 0.01 && dy.abs() < 0.01 {
                return Ok(());
            }
            let mock = self.hosts[driver].mock.clone();
            if dy != 0.0 {
                glide(&mock, 0.0, dy);
            }
            if at != target_host {
                glide(
                    &mock,
                    if dx > 0.0 { W - 1.0 - cx + 120.0 } else { -cx - 120.0 },
                    0.0,
                );
            } else if dx != 0.0 {
                glide(&mock, dx, 0.0);
            }
        }
        Err(format!("go_to({driver} -> {target_host} ({x}, {y})) did not converge"))
    }

    /// Execute one action, returning any immediate invariant violation.
    fn execute(&mut self, idx: usize, action: &Action) -> Result<(), String> {
        self.log(format!("#{idx} {action:?}"));
        match *action {
            Action::CleanMove { driver, hand, kind } => self.exec_clean_move(driver, hand, kind),
            Action::Move { driver, dx, dy, steps, step_ms } => {
                self.exec_free_move(driver, f64::from(dx), f64::from(dy), steps, step_ms)
            }
            Action::MouseButton { host, button, down } => {
                if !self.hosts[host].asleep {
                    let is_down = self.hosts[host].hand_buttons.contains(&button);
                    if down != is_down {
                        self.emit_button(host, button, down);
                    }
                }
                Ok(())
            }
            Action::KeyEdge { host, usage, down } => {
                if !self.hosts[host].asleep {
                    let is_down = self.hosts[host].hand_keys.contains(&usage);
                    if down != is_down {
                        self.emit_key(host, usage, down);
                    }
                }
                Ok(())
            }
            Action::TypeBurst { host, count, hold_ms, gap_ms } => {
                self.exec_type_burst(host, count, hold_ms, gap_ms)
            }
            Action::Shortcut { host, chord, leave_modifier_held } => {
                self.exec_shortcut(host, chord, leave_modifier_held)
            }
            Action::JumpHotkey { host, target, repeat } => {
                self.exec_jump_hotkey(host, target, repeat)
            }
            Action::RaceJumpAndCross { driver, jumper, dir_right, target } => {
                self.exec_race_jump_and_cross(driver, jumper, dir_right, target)
            }
            Action::TwoKeyboardJumpRace { host_a, target_a, host_b, target_b } => {
                self.exec_two_keyboard_jump_race(host_a, target_a, host_b, target_b)
            }
            Action::JumpAndBackCheck { host, target_slot } => {
                self.exec_jump_and_back_check(host, target_slot)
            }
            Action::StayToggle { host, via_hotkey, set_on } => {
                self.exec_stay_toggle(host, via_hotkey, set_on)
            }
            Action::PushPinnedEdges { driver, fast } => self.exec_push_pinned(driver, fast),
            Action::ToggleTranslation { host, on } => {
                let mut opts = self.hosts[host].engine.snapshot().options;
                opts.shortcut_translation = on;
                self.hosts[host].engine.set_options(opts);
                Ok(())
            }
            Action::ChangeSpaceOption { host, change } => {
                let mut opts = self.hosts[host].engine.snapshot().options;
                match change {
                    SpaceOptChange::ModifierLayout(l) => {
                        opts.modifier_layout = l;
                        self.remapped_while_held |=
                            self.hosts.iter().flat_map(|h| &h.hand_keys).any(|&u| seam_proto::keymap::is_modifier(u));
                    }
                    SpaceOptChange::CombineDevices(c) => opts.combine_devices = c,
                }
                self.hosts[host].engine.set_options(opts);
                Ok(())
            }
            Action::ClipboardCopy { host, tag } => {
                self.hosts[host]
                    .mock
                    .clipboard()
                    .set_external(ClipboardContent::Text {
                        plain: format!("stress-clip-{tag}"),
                        html: None,
                    });
                self.clipboard_copies += 1;
                Ok(())
            }
            Action::EmergencyRelease { host, physical_chord } => {
                self.exec_emergency_release(host, physical_chord)
            }
            Action::HostAvailability { host, change } => self.exec_availability(host, change),
            Action::LinkFault { a, b, fault } => self.exec_link_fault(a, b, fault),
            Action::Wait { ms } => {
                std::thread::sleep(Duration::from_millis(u64::from(ms)));
                Ok(())
            }
            Action::ComputerLeaveAndReturn { host, leave_space, downtime_ms, jump_while_away } => {
                self.exec_leave_and_return(host, leave_space, downtime_ms, jump_while_away)
            }
            Action::MonitorChange { host, config } => self.exec_monitor_change(host, config),
            Action::ReleaseAllHands => {
                self.release_all_hands();
                Ok(())
            }
        }
    }

    /// Clean-link position-checked movement, reusing `crossing_bench`'s `Hand`, `Reference`,
    /// `TOLERANCE`, `jitter`, and `report_in_handover` (filtering ONLY the documented race).
    fn exec_clean_move(
        &mut self,
        driver: usize,
        hand: BenchHand,
        kind: MoveKind,
    ) -> Result<(), String> {
        let udp_loss = matches!(self.config.link_mode, LinkMode::Delayed { udp_drop_pct, .. } if udp_drop_pct > 0);
        let can_check_exact = self.active_faults.is_empty()
            && !udp_loss
            && !self.hosts.iter().any(|h| h.asleep || h.locked || h.reject_armed)
            && !self.any_independent()
            && self.canonical_layout
            && self.hosts.iter().all(|h| h.hand_buttons.is_empty() && h.hand_keys.is_empty())
            && self.all_connected("udp");

        if !can_check_exact {
            // Still exercise the movement freely even when exact position isn't well-defined
            // (e.g., mid-fault or multi-monitor), while still checking Stay-here is never crossed.
            let dir = match kind {
                MoveKind::CrossRight => 1.0,
                MoveKind::CrossLeft => -1.0,
                MoveKind::FastThereAndBack { dir_right }
                | MoveKind::CornerDiagonal { dir_right }
                | MoveKind::WiggleEdge { dir_right }
                | MoveKind::DragAcross { dir_right } => if dir_right { 1.0 } else { -1.0 },
            };
            return self.exec_free_move(driver, 450.0 * dir, 0.0, 8, 2);
        }

        // Only run exact cross-border check if driver actually moves the cursor (either combine_devices
        // is on, or driver currently holds/drives the cursor).
        let (cur_host, _, _) = match self.settle_strict(Duration::from_secs(4)) {
            Ok(v) => v,
            Err(e) => return Err(format!("CleanMove pre-settle: {e}")),
        };
        let combine = self.hosts[driver].engine.snapshot().options.combine_devices;
        if !combine && cur_host != driver {
            // Skip go_to with another host's mouse when combine_devices is off (moving driver's
            // mouse would FocusTake back to driver first, which is tested by Move).
            return self.exec_free_move(driver, 300.0, 0.0, 6, 2);
        }

        let dir_right = match kind {
            MoveKind::CrossRight => true,
            MoveKind::CrossLeft => false,
            MoveKind::FastThereAndBack { dir_right }
            | MoveKind::CornerDiagonal { dir_right }
            | MoveKind::WiggleEdge { dir_right }
            | MoveKind::DragAcross { dir_right } => dir_right,
        };
        let start_host = if self.pinned_host.is_some() {
            cur_host
        } else if dir_right {
            cur_host.min(self.hosts.len() - 2)
        } else {
            cur_host.max(1)
        };
        let dir = if dir_right { 1.0 } else { -1.0 };
        let (from_edge, start_y) = match kind {
            MoveKind::CornerDiagonal { .. } => (200.5, 80.5),
            _ => (300.5, 450.5),
        };
        let start_x = if dir_right { W - 1.0 - from_edge } else { from_edge };

        // If pinned, stay on pinned host and don't try to cross in go_to.
        let cur_pinned = self.pinned_host.is_some()
            || self.hosts[cur_host].engine.snapshot().stay.is_some();
        if !cur_pinned {
            self.go_to(driver, start_host, start_x, start_y)?;
        }
        let (host, x, y) = self.settle_strict(Duration::from_secs(4))?;
        let walled = self.hosts[host].engine.snapshot().stay.is_some();
        for h in &self.hosts {
            h.mock.take_os_swallowed();
        }
        let parks_before: u64 = self.hosts.iter().map(|h| h.mock.driven_from_park()).sum();
        let driver_inj_mark = self.hosts[driver].mock.injected().len();
        let mut reference = Reference {
            hosts: self.hosts.len(),
            host,
            x,
            y,
            crossings: 0,
            walled,
        };

        let strokes: Vec<(f64, f64, u64, u64)> = match kind {
            // (dx, dy, stroke_ms, pause_after_ms)
            MoveKind::CrossRight | MoveKind::CrossLeft => vec![(600.0 * dir, 0.0, 40, 0)],
            MoveKind::FastThereAndBack { .. } => {
                // In 24 ms a trackpad reports three times, and the middle report would carry 450
                // points: no finger does that, and `split_warp_jump` documents that it takes such
                // a change of speed right after a crossing for the jump macOS adds itself.
                let ms = if hand == BenchHand::Trackpad { 40 } else { 24 };
                vec![
                    (600.0 * dir, 0.0, ms, 0),
                    (-60.0 * dir, 0.0, 16, 0),
                    (-640.0 * dir, 0.0, ms, 200),
                    (-100.0 * dir, 0.0, 16, 0),
                ]
            }
            MoveKind::CornerDiagonal { .. } => {
                vec![(400.0 * dir, -48.0, 24, 0), (100.0 * dir, 200.0, 24, 0)]
            }
            MoveKind::WiggleEdge { .. } => vec![
                (330.0 * dir, 0.0, 16, 0),
                (-60.0 * dir, 0.0, 16, 0),
                (60.0 * dir, 0.0, 16, 0),
                (-60.0 * dir, 0.0, 16, 300),
                (400.0 * dir, 0.0, 24, 0),
            ],
            MoveKind::DragAcross { .. } => vec![(500.0 * dir, 0.0, 40, 40), (100.0 * dir, 0.0, 16, 0)],
        };

        let is_drag = matches!(kind, MoveKind::DragAcross { .. });
        if is_drag {
            self.emit_key(driver, LSHIFT, true);
            self.emit_button(driver, Button::Left, true);
        }

        let mut clock = Instant::now();
        let mut reported = Vec::new();
        for (si, (dx, dy, ms, pause_ms)) in strokes.into_iter().enumerate() {
            if is_drag && si == 1 {
                self.emit_button(driver, Button::Left, false);
                self.emit_key(driver, LSHIFT, false);
            }
            let (every, reports) = hand.reports(dx, dy, ms);
            for (rdx, rdy) in reports {
                pace(clock + jitter(&self.dice, every));
                clock += every;
                let went = Instant::now();
                self.hosts[driver].mock.hid(rdx, rdy);
                reported.push((went, Instant::now()));
                if self.hosts[driver].mock.take_os_swallowed() == (0.0, 0.0) {
                    reference.step(rdx, rdy);
                }
                if walled {
                    let active = self.hosts[host].engine.snapshot().active_host;
                    if active != self.hosts[host].id {
                        return Err(format!(
                            "Stay here crossed during CleanMove ({kind:?}) on host {host}: active became {:?}",
                            self.host_idx(active)
                        ));
                    }
                }
            }
            if pause_ms > 0 {
                clock = clock.max(Instant::now()) + Duration::from_millis(pause_ms);
                pace(clock);
            }
        }
        if is_drag && self.hosts[driver].hand_buttons.contains(&Button::Left) {
            self.emit_button(driver, Button::Left, false);
            self.emit_key(driver, LSHIFT, false);
        }

        let (end_host, ex, ey) = self.settle_strict(Duration::from_secs(5))?;
        // The one known race: a report of the driver's own device inside the hand-over of the
        // cursor to its computer. It is taken at the park point, or meets the border before the
        // travel that was made before it. Never excused against a wall.
        let driver_injected = self.hosts[driver].mock.injected_since(driver_inj_mark);
        let in_handover = !walled && report_in_handover(&reported, &driver_injected);
        let nearest_us = driver_injected
            .iter()
            .filter(|(_, event)| matches!(event, InjectedEvent::MoveAbs { .. }))
            .flat_map(|(placed, _)| {
                reported.iter().map(move |(start, end)| {
                    if *start <= *placed && *end >= *placed {
                        0
                    } else if *end < *placed {
                        placed.duration_since(*end).as_micros()
                    } else {
                        start.duration_since(*placed).as_micros()
                    }
                })
            })
            .min();
        let parks_after: u64 = self.hosts.iter().map(|h| h.mock.driven_from_park()).sum();
        if parks_after != parks_before && !in_handover {
            return Err(format!(
                "CleanMove ({kind:?}): cursor driven from park point {} times (nearest report to a hand-over: {nearest_us:?} us)",
                parks_after - parks_before
            ));
        }

        // Documented wall slack when remotely driven cursor hits a wall (outer/pinned) and turns back.
        let wall_slack = if driver != reference.host
            && (walled || matches!(kind, MoveKind::FastThereAndBack { .. }))
        {
            40.0
        } else {
            0.0
        };
        let loose = matches!(kind, MoveKind::WiggleEdge { .. });

        let pos_mismatch = end_host != reference.host
            || (!loose
                && ((ex - reference.x).abs() > TOLERANCE + wall_slack
                    || (ey - reference.y).abs() > TOLERANCE));

        if pos_mismatch {
            // Check ONLY for the known race ("the hand-over of the
            // cursor to its driver is left as it is"): a report landing inside the ~0.1 ms
            // hand-over window on the driver's own host. Never filter if walled!
            if in_handover {
                self.handover_races += 1;
                self.log(format!(
                    "known handover race skipped in CleanMove ({kind:?}): got ({end_host}, {ex:.1}, {ey:.1}) vs ref ({}, {:.1}, {:.1})",
                    reference.host, reference.x, reference.y
                ));
                return Ok(());
            }
            return Err(format!(
                "CleanMove ({kind:?}, {hand:?}, driver={driver}, walled={walled}): cursor at host {end_host} ({ex:.1}, {ey:.1}), expected host {} ({:.1}, {:.1}) (nearest report to a hand-over: {nearest_us:?} us)",
                reference.host, reference.x, reference.y
            ));
        }
        self.clean_moves_checked += 1;
        Ok(())
    }

    fn exec_free_move(
        &mut self,
        driver: usize,
        dx: f64,
        dy: f64,
        steps: u8,
        step_ms: u8,
    ) -> Result<(), String> {
        if self.hosts[driver].asleep {
            return Ok(());
        }
        let combine = self.hosts[driver].engine.snapshot().options.combine_devices;
        // If combine_devices is off and driver is NOT the pinned host, moving driver's own mouse
        // (>6 units) deliberately takes focus home via FocusTake, which ends the pin by design.
        // Likewise, moving an ungrabbed independent peer's own mouse can cross off THAT peer's
        // screen (not the pinned host's) and take focus by design.
        let driver_can_steal = self.pinned_host.is_some_and(|p| p != driver)
            && (!combine || !self.hosts[driver].mock.is_grabbed());
        if driver_can_steal {
            self.pinned_host = None;
        }
        let steps = steps.max(1) as usize;
        let step_dx = dx / steps as f64;
        let step_dy = dy / steps as f64;
        for _ in 0..steps {
            self.hosts[driver].mock.hid(step_dx, step_dy);
            if let Some(p) = self.pinned_host {
                // While pinned and no link fault / sleep / steal, edge crossing must never leave p!
                if self.active_faults.is_empty() && !self.hosts[p].asleep {
                    let active = self.hosts[p].engine.snapshot().active_host;
                    if active != self.hosts[p].id && !self.links_held() {
                        // A lost link ends the pin: the others must get the cursor back.
                        self.pinned_host = None;
                        continue;
                    }
                    if active != self.hosts[p].id {
                        return Err(format!(
                            "Stay here crossed during Move(driver={driver}) on pinned host {p}: active={:?}",
                            self.host_idx(active)
                        ));
                    }
                }
            }
            if step_ms > 0 {
                std::thread::sleep(Duration::from_millis(u64::from(step_ms)));
            }
        }
        // Moving across a border from an emergency-released or independent host clears it if grabbed.
        if self.hosts[driver].mock.is_grabbed() {
            self.hosts[driver].may_be_independent = false;
            self.hosts[driver].emergency_locked = false;
        }
        Ok(())
    }

    fn exec_type_burst(
        &mut self,
        host: usize,
        count: u8,
        hold_ms: u8,
        gap_ms: u8,
    ) -> Result<(), String> {
        if self.hosts[host].asleep {
            return Ok(());
        }
        let count = (count as usize).clamp(1, TYPING_POOL.len());
        // A clean typing burst requires: no active network faults, no sleeping/locked hosts,
        // clean/relay link with all hosts online on udp, no modifiers held on `host`, and
        // unified focus (or host is focus).
        let no_mods_on_host = self.hosts[host]
            .hand_keys
            .iter()
            .all(|u| !seam_proto::keymap::is_modifier(*u));
        let clean_window = no_mods_on_host
            && !self.any_fault_or_sleep()
            && self.all_connected("udp")
            && !self.any_independent();

        // If clean, settle briefly before measuring so focus is unambiguous.
        let expected_focus_before = if clean_window {
            self.wait_quiet(Duration::from_secs(3)).ok().map(|last| {
                let focus_id = last[host].active;
                self.host_idx(focus_id)
            })
        } else {
            None
        }
        .flatten();

        let inj_before: Vec<usize> = self.hosts.iter().map(|h| h.mock.injected().len()).collect();
        let mut burst_sent = Vec::with_capacity(count);
        let mut observed_focus: BTreeSet<usize> = BTreeSet::new();
        for h in &self.hosts {
            if let Some(i) = self.host_idx(h.engine.snapshot().active_host) {
                observed_focus.insert(i);
            }
        }
        // With combine_devices off, typing on a non-focus host steals focus back to `host`
        // and replays locally on `host`.
        if !self.hosts[host].engine.snapshot().options.combine_devices {
            observed_focus.insert(host);
            if self.pinned_host.is_some_and(|p| p != host) {
                self.pinned_host = None;
            }
        }

        for _ in 0..count {
            let usage = TYPING_POOL[self.typing_cursor % TYPING_POOL.len()];
            self.typing_cursor += 1;
            let taken = self.emit_key(host, usage, true);
            burst_sent.push((usage, taken));
            if hold_ms > 0 {
                std::thread::sleep(Duration::from_millis(u64::from(hold_ms)));
            }
            self.emit_key(host, usage, false);
            for h in &self.hosts {
                if let Some(i) = self.host_idx(h.engine.snapshot().active_host) {
                    observed_focus.insert(i);
                }
            }
            if gap_ms > 0 {
                std::thread::sleep(Duration::from_millis(u64::from(gap_ms)));
            }
        }

        // Wait for clean-window keys to arrive before inspecting.
        if clean_window {
            let want_taken = burst_sent.iter().filter(|(_, t)| *t).count();
            if want_taken > 0 {
                let _ = wait_until(Duration::from_secs(3), || {
                    let got: usize = self
                        .hosts
                        .iter()
                        .enumerate()
                        .map(|(i, h)| {
                            h.mock
                                .injected_since(inj_before[i])
                                .iter()
                                .filter(|(_, ev)| {
                                    matches!(
                                        ev,
                                        InjectedEvent::Key { usage, down: true }
                                            if burst_sent.iter().any(|(u, _)| u == usage)
                                    )
                                })
                                .count()
                        })
                        .sum();
                    got >= want_taken
                });
            }
            std::thread::sleep(Duration::from_millis(40));
        } else {
            // Give local/in-flight events a tiny moment so we can still catch duplicates/reordering.
            std::thread::sleep(Duration::from_millis(25));
        }

        for h in &self.hosts {
            if let Some(i) = self.host_idx(h.engine.snapshot().active_host) {
                observed_focus.insert(i);
            }
        }

        // Collect every arrival of burst keys across all hosts (both local !taken and injected).
        let mut arrivals_by_key: HashMap<u16, Vec<(usize, Instant)>> = HashMap::new();
        let mut all_arrivals: Vec<(Instant, usize, u16)> = Vec::new();
        for (i, h) in self.hosts.iter().enumerate() {
            for (when, ev) in h.mock.injected_since(inj_before[i]) {
                if let InjectedEvent::Key { usage, down: true } = ev {
                    if burst_sent.iter().any(|(u, _)| *u == usage) {
                        arrivals_by_key.entry(usage).or_default().push((i, when));
                        all_arrivals.push((when, i, usage));
                    }
                }
            }
        }
        all_arrivals.sort_by_key(|a| a.0);

        // 1. Check no key went to two computers, no duplicate, and no unpermitted loss.
        let mut last_seq: Option<usize> = None;
        for (seq, &(usage, taken)) in burst_sent.iter().enumerate() {
            let inj = arrivals_by_key.get(&usage).map(Vec::as_slice).unwrap_or(&[]);
            if !taken {
                // Went locally to `host`: MUST NOT ALSO be injected anywhere!
                if !inj.is_empty() {
                    return Err(format!(
                        "TypeBurst: key 0x{usage:02X} went locally to host {host} AND was injected on {:?}",
                        inj.iter().map(|(h, _)| *h).collect::<Vec<_>>()
                    ));
                }
                if let Some(prev) = last_seq {
                    if seq <= prev {
                        return Err(format!("TypeBurst: key 0x{usage:02X} out of order"));
                    }
                }
                last_seq = Some(seq);
            } else {
                // Taken by Seam: must arrive on AT MOST ONE computer, ONCE.
                if inj.len() > 1 {
                    return Err(format!(
                        "TypeBurst: key 0x{usage:02X} arrived {} times across hosts {:?}",
                        inj.len(),
                        inj.iter().map(|(h, _)| *h).collect::<Vec<_>>()
                    ));
                }
                if clean_window && inj.is_empty() {
                    return Err(format!(
                        "TypeBurst: key 0x{usage:02X} (seq {seq}/{count}) lost on a clean link (host={host}, expected_focus={expected_focus_before:?})"
                    ));
                }
                if let Some(&(dst, _)) = inj.first() {
                    if !observed_focus.contains(&dst) {
                        return Err(format!(
                            "TypeBurst: key 0x{usage:02X} from host {host} went to WRONG host {dst} (observed focus hosts: {observed_focus:?})"
                        ));
                    }
                    if clean_window {
                        let combine = self.hosts[host].engine.snapshot().options.combine_devices;
                        if let Some(exp) = expected_focus_before {
                            let ok_dst = if combine {
                                dst == exp
                            } else {
                                // With combine_devices off, the driver forwards to `exp` while a
                                // non-driver steals focus back and replays locally on `host`.
                                dst == exp || dst == host
                            };
                            if !ok_dst {
                                return Err(format!(
                                    "TypeBurst: key 0x{usage:02X} from host {host} landed on host {dst}, expected {exp} (combine={combine})"
                                ));
                            }
                        }
                    }
                }
            }
        }

        // 2. Check arrival order of injected keys matches send order (within each destination host).
        for dst in 0..self.hosts.len() {
            let mut prev_pos: Option<usize> = None;
            for (_, _h, usage) in all_arrivals.iter().filter(|(_, h, _)| *h == dst) {
                let pos = burst_sent.iter().position(|(u, _)| u == usage).unwrap();
                if let Some(prev) = prev_pos {
                    // A key sent while the cursor was passing through the computer it was sent to
                    // goes on from there, and a later one sent straight to the new place can
                    // overtake it when the link is slower than the typing.
                    let passed_through = self.hosts.len() > 2 && observed_focus.len() > 1;
                    if pos <= prev && !passed_through {
                        return Err(format!(
                            "TypeBurst: keys arrived out of order on host {dst} (seq {pos} after {prev})"
                        ));
                    }
                }
                prev_pos = Some(pos);
            }
        }

        if clean_window {
            self.clean_typing_checked += 1;
        }
        Ok(())
    }

    fn exec_shortcut(
        &mut self,
        host: usize,
        chord: ShortcutKind,
        leave_modifier_held: bool,
    ) -> Result<(), String> {
        if self.hosts[host].asleep {
            return Ok(());
        }
        let mac = self.hosts[host].os == Os::MacOs;
        // Build (modifiers_to_press, keys_to_tap).
        let (mods, taps): (Vec<u16>, Vec<u16>) = match chord {
            ShortcutKind::Copy => (vec![if mac { LGUI } else { LCTRL }], vec![hid::KEY_C]),
            ShortcutKind::AppSwitcherHeld => (
                vec![if mac { LGUI } else { LALT }],
                vec![hid::KEY_TAB, hid::KEY_TAB, hid::KEY_RIGHT_ARROW],
            ),
            ShortcutKind::WordLeft => (
                vec![if mac { LALT } else { LCTRL }],
                vec![hid::KEY_LEFT_ARROW],
            ),
            ShortcutKind::LineEnd => {
                if mac {
                    (vec![LGUI], vec![hid::KEY_RIGHT_ARROW])
                } else {
                    (vec![], vec![hid::KEY_END])
                }
            }
            ShortcutKind::WinTapSpotlight => (vec![LGUI], vec![]),
            ShortcutKind::AltGrChar => (vec![RALT], vec![hid::KEY_E]),
            ShortcutKind::CloseApp => {
                if mac {
                    (vec![LGUI], vec![hid::KEY_Q])
                } else {
                    (vec![LALT], vec![hid::KEY_F4])
                }
            }
            ShortcutKind::LockShortcut => (vec![LCTRL, LGUI], vec![hid::KEY_Q]),
            ShortcutKind::Screenshot => (vec![LGUI, LSHIFT], vec![hid::KEY_4]),
            ShortcutKind::ForceQuit => (vec![LCTRL, LSHIFT], vec![hid::KEY_ESCAPE]),
        };

        let mut pressed_mods = Vec::new();
        for &m in &mods {
            if !self.hosts[host].hand_keys.contains(&m) {
                self.emit_key(host, m, true);
                pressed_mods.push(m);
            }
        }
        std::thread::sleep(Duration::from_millis(5));
        for &k in &taps {
            let already = self.hosts[host].hand_keys.contains(&k);
            if !already {
                self.emit_key(host, k, true);
                std::thread::sleep(Duration::from_millis(6));
                self.emit_key(host, k, false);
                std::thread::sleep(Duration::from_millis(4));
            }
        }
        if !leave_modifier_held || mods.is_empty() {
            for m in pressed_mods.into_iter().rev() {
                self.emit_key(host, m, false);
            }
        }
        Ok(())
    }

    /// Helper: true if `host` is currently input-blocked (`System`, Windows `Lock`, or
    /// `InputBlock::Injection` after `RejectNextEntry`), in which case `make_capture_sink`
    /// intentionally returns `false` and lets all local input go straight to `host`'s OS.
    fn host_is_input_blocked(&self, host: usize) -> bool {
        let host_id = self.hosts[host].id;
        self.hosts[host].asleep
            || (self.hosts[host].locked && self.hosts[host].os == Os::Windows)
            || self.hosts.iter().enumerate().any(|(i, h)| {
                i != host
                    && h.engine.snapshot().peers.iter().any(|p| {
                        p.id == host_id
                            && p.online
                            && p.input_status != seam_proto::InputAvailability::Available
                    })
            })
    }

    fn exec_jump_hotkey(
        &mut self,
        host: usize,
        target: JumpTarget,
        repeat: u8,
    ) -> Result<(), String> {
        if self.hosts[host].asleep {
            return Ok(());
        }
        let key = target.key();
        let button_held = !self.hosts[host].hand_buttons.is_empty()
            && !self.hosts[host].dropped_local_state;
        self.let_typed_arrive(key);
        if button_held {
            // Another keyboard's jump that is still on its way would look like this one's.
            std::thread::sleep(self.link_settle());
        }
        let was_grabbed = self.hosts[host].mock.is_grabbed();
        let blocked_before = self.host_is_input_blocked(host);
        let mut cues = self.hosts[host].engine.subscribe();
        while cues.try_recv().is_ok() {}

        let inj_before: Vec<usize> = self.hosts.iter().map(|h| h.mock.injected().len()).collect();
        let active_before = self.hosts[host].engine.snapshot().active_host;

        let mut any_swallowed = false;
        let repeats = repeat.clamp(1, 4);
        for r in 0..repeats {
            let (swallowed, exact_mods) = self.press_hotkey(host, key);
            if swallowed {
                // A jump that is not refused ends the pin, and on a slow link only later than this
                // looks at it. A pin that stayed is found again by the next `StayToggle`.
                self.pinned_host = None;
            }
            let blocked_now = blocked_before || self.host_is_input_blocked(host);
            if exact_mods {
                if !swallowed && (was_grabbed || !blocked_now) {
                    // Re-check once after 10ms in case entry_refused just happened on the inject thread.
                    std::thread::sleep(Duration::from_millis(10));
                    if !self.host_is_input_blocked(host) {
                        return Err(format!(
                            "JumpHotkey({target:?}) on host {host} was NOT swallowed by Seam!"
                        ));
                    }
                }
                if swallowed {
                    any_swallowed = true;
                }
            }
            if r + 1 < repeats {
                std::thread::sleep(Duration::from_millis(8));
            }
        }

        if any_swallowed {
            // Give a moment for any stray key to appear on any host, and verify trigger key never leaked!
            std::thread::sleep(Duration::from_millis(30));
            for (i, h) in self.hosts.iter().enumerate() {
                let leaked = h
                    .mock
                    .injected_since(inj_before[i])
                    .into_iter()
                    .any(|(_, ev)| matches!(ev, InjectedEvent::Key { usage, .. } if usage == key));
                if leaked {
                    return Err(format!(
                        "JumpHotkey({target:?}) trigger key 0x{key:02X} leaked to host {i}!"
                    ));
                }
            }

            // If a mouse button was physically held on `host` (and no clean-state interruption),
            // jump MUST be refused with `jump:drag`!
            if button_held && !self.any_fault_or_sleep() && !self.host_is_input_blocked(host) {
                let target_is_same = match target {
                    JumpTarget::Slot(s) => self
                        .hosts[host]
                        .engine
                        .snapshot()
                        .jump_order
                        .get(s.saturating_sub(1))
                        .is_some_and(|id| *id == active_before),
                    _ => false,
                };
                let target_missing = match target {
                    JumpTarget::Slot(s) => s > self.hosts.len(),
                    _ => false,
                };
                if !target_is_same && !target_missing {
                    let mut saw_refusal = false;
                    let deadline = Instant::now() + Duration::from_millis(200);
                    while Instant::now() < deadline {
                        match cues.try_recv() {
                            Ok(EngineEvent::Cue { code, .. }) if code.starts_with("jump:") => {
                                saw_refusal = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => std::thread::sleep(Duration::from_millis(5)),
                        }
                    }
                    if !saw_refusal {
                        let active_after = self.hosts[host].engine.snapshot().active_host;
                        if active_after != active_before {
                            return Err(format!(
                                "JumpHotkey({target:?}) on host {host} succeeded while mouse button was held!"
                            ));
                        }
                    }
                }
            }

            // If target is a slot > hosts (always missing) or a sleeping host,
            // jump must NOT move cursor to that target!
            if let JumpTarget::Slot(slot) = target {
                if slot > self.hosts.len() && !self.any_fault_or_sleep() {
                    let mut saw_no_comp = false;
                    let deadline = Instant::now() + Duration::from_millis(150);
                    while Instant::now() < deadline {
                        match cues.try_recv() {
                            Ok(EngineEvent::Cue { code, .. }) if code == "jump:noComputer" => {
                                saw_no_comp = true;
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => std::thread::sleep(Duration::from_millis(5)),
                        }
                    }
                    if !saw_no_comp && !self.host_is_input_blocked(host) {
                        let active_after = self.hosts[host].engine.snapshot().active_host;
                        if active_after != active_before {
                            return Err(format!(
                                "JumpHotkey to missing slot {slot} moved cursor from {:?} to {:?}",
                                self.host_idx(active_before),
                                self.host_idx(active_after)
                            ));
                        }
                    }
                } else if slot <= self.hosts.len() && self.hosts[slot - 1].asleep {
                    let target_id = self.hosts[slot - 1].id;
                    let jumper_knows_asleep = self.hosts[host]
                        .engine
                        .snapshot()
                        .peers
                        .iter()
                        .any(|p| {
                            p.id == target_id
                                && p.input_status != seam_proto::InputAvailability::Available
                        });
                    if jumper_knows_asleep {
                        let active_after = self.hosts[host].engine.snapshot().active_host;
                        if active_after == target_id {
                            return Err(format!(
                                "JumpHotkey moved cursor to sleeping host {} (jumper already knew it was asleep)",
                                slot - 1
                            ));
                        }
                    }
                }
            }

            // A successful jump (no refusal cue) clears Stay here and clears `host`'s independence.
            let missing_slot = matches!(target, JumpTarget::Slot(s) if s > self.hosts.len());
            let target_unavailable = match target {
                JumpTarget::Slot(s) if s >= 1 && s <= self.hosts.len() => {
                    self.hosts[s - 1].asleep
                        || (self.hosts[s - 1].locked && self.hosts[s - 1].os == Os::Windows)
                }
                _ => false,
            };
            let target_is_self_already_focus = match target {
                JumpTarget::Slot(s) if s >= 1 && s <= self.hosts.len() => {
                    self.hosts[host]
                        .engine
                        .snapshot()
                        .jump_order
                        .get(s - 1)
                        .is_some_and(|&id| id == self.hosts[host].id && active_before == self.hosts[host].id)
                }
                _ => false,
            };
            if !missing_slot
                && !target_unavailable
                && !target_is_self_already_focus
                && self.hosts[host].hand_buttons.is_empty()
                && self.hosts[host].engine.snapshot().active_host != active_before
            {
                // The cursor may have moved for another reason (a `Focus` heard from a peer after
                // a restart here): that leaves this computer's own devices with it.
                if !self.hosts[host].engine.test_independent() {
                    self.hosts[host].may_be_independent = false;
                    self.hosts[host].emergency_locked = false;
                }
            }
        }
        Ok(())
    }

    fn exec_race_jump_and_cross(
        &mut self,
        driver: usize,
        jumper: usize,
        dir_right: bool,
        target: JumpTarget,
    ) -> Result<(), String> {
        if self.hosts[driver].asleep || self.hosts[jumper].asleep {
            return Ok(());
        }
        let dir = if dir_right { 1.0 } else { -1.0 };
        let (_, reports) = BenchHand::Mouse1000.reports(900.0 * dir, 0.0, 24);
        let mid = reports.len() / 2;
        for (i, (dx, dy)) in reports.into_iter().enumerate() {
            self.hosts[driver].mock.hid(dx, dy);
            if i == mid {
                self.exec_jump_hotkey(jumper, target, 1)?;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.pinned_host = None;
        Ok(())
    }

    fn exec_two_keyboard_jump_race(
        &mut self,
        host_a: usize,
        target_a: JumpTarget,
        host_b: usize,
        target_b: JumpTarget,
    ) -> Result<(), String> {
        if self.hosts[host_a].asleep || self.hosts[host_b].asleep {
            return Ok(());
        }
        // Press jump on A, then immediately (0-2ms later) press jump on B so both Focus/FocusGrant
        // messages race in flight!
        let _ = self.press_hotkey(host_a, target_a.key());
        std::thread::sleep(Duration::from_millis(1));
        let _ = self.press_hotkey(host_b, target_b.key());
        self.pinned_host = None;
        Ok(())
    }

    fn exec_jump_and_back_check(&mut self, host: usize, target_slot: usize) -> Result<(), String> {
        let can_check = self.active_faults.is_empty()
            && !self.hosts.iter().any(|h| h.asleep || h.locked || h.reject_armed)
            && !self.any_independent()
            && self.hosts.iter().all(|h| h.hand_buttons.is_empty() && h.hand_keys.is_empty())
            && self.all_connected("udp")
            && !self.host_is_input_blocked(host);
        if !can_check || target_slot == 0 || target_slot > self.hosts.len() {
            return self.exec_jump_hotkey(host, JumpTarget::Slot(target_slot), 1);
        }
        let (start_host, sx, sy) = self.settle_strict(Duration::from_secs(4))?;
        let order = self.hosts[host].engine.snapshot().jump_order;
        let Some(&target_id) = order.get(target_slot - 1) else {
            return Ok(());
        };
        let Some(target_idx) = self.host_idx(target_id) else {
            return Ok(());
        };
        if target_idx == start_host {
            return Ok(());
        }
        let parks_before: u64 = self.hosts.iter().map(|h| h.mock.driven_from_park()).sum();
        let (sw1, _) = self.press_hotkey(host, JumpTarget::Slot(target_slot).key());
        if !sw1 {
            return Err(format!("JumpAndBackCheck: jump hotkey not swallowed on host {host}"));
        }
        let (arrived_host, _, _) = self.settle_strict(Duration::from_secs(4))?;
        if arrived_host != target_idx {
            return Err(format!(
                "JumpAndBackCheck: jumped to slot {target_slot} (host {target_idx}), landed on host {arrived_host}"
            ));
        }
        let (sw2, _) = self.press_hotkey(host, JumpTarget::Back.key());
        if !sw2 {
            return Err(format!("JumpAndBackCheck: Back hotkey not swallowed on host {host}"));
        }
        let (back_host, bx, by) = self.settle_strict(Duration::from_secs(4))?;
        if back_host != start_host {
            return Err(format!(
                "JumpAndBackCheck: Back returned to host {back_host}, expected {start_host}"
            ));
        }
        if (bx - sx).abs() > TOLERANCE || (by - sy).abs() > TOLERANCE {
            return Err(format!(
                "JumpAndBackCheck: Back landed at ({bx:.1}, {by:.1}) on host {start_host}, expected ({sx:.1}, {sy:.1})"
            ));
        }
        let parks_after: u64 = self.hosts.iter().map(|h| h.mock.driven_from_park()).sum();
        if parks_after != parks_before {
            return Err(format!(
                "JumpAndBackCheck: cursor driven from park point {} times",
                parks_after - parks_before
            ));
        }
        self.pinned_host = None;
        self.jump_back_checks += 1;
        Ok(())
    }

    fn exec_stay_toggle(
        &mut self,
        host: usize,
        via_hotkey: bool,
        set_on: bool,
    ) -> Result<(), String> {
        if self.hosts[host].asleep {
            return Ok(());
        }
        if via_hotkey {
            self.let_typed_arrive(hid::KEY_0);
            let was_grabbed = self.hosts[host].mock.is_grabbed();
            let blocked_before = self.host_is_input_blocked(host);
            let inj_before: Vec<usize> = self.hosts.iter().map(|h| h.mock.injected().len()).collect();
            let (swallowed, exact_mods) = self.press_hotkey(host, hid::KEY_0);
            if exact_mods {
                if !swallowed && (was_grabbed || !blocked_before) {
                    std::thread::sleep(Duration::from_millis(10));
                    if !self.host_is_input_blocked(host) {
                        return Err(format!("Stay hotkey on host {host} was NOT swallowed"));
                    }
                }
                if swallowed {
                    std::thread::sleep(Duration::from_millis(35));
                    for (i, h) in self.hosts.iter().enumerate() {
                        let leaked = h
                            .mock
                            .injected_since(inj_before[i])
                            .into_iter()
                            .any(|(_, ev)| matches!(ev, InjectedEvent::Key { usage: hid::KEY_0, .. }));
                        if leaked {
                            return Err(format!("Stay hotkey KEY_0 leaked to host {i}"));
                        }
                    }
                }
            }
        } else {
            let _ = self.hosts[host].engine.set_stay(set_on);
            std::thread::sleep(Duration::from_millis(30));
        }

        // Wait for StayNote request + state broadcast to settle (especially on Delayed/Bursts links)
        // before recording `pinned_host`, so an in-flight unpin request cannot fool `PushPinnedEdges`.
        if self.active_faults.is_empty() {
            std::thread::sleep(self.link_settle());
        }

        // Update tracked `pinned_host` from actual focus host state only when all hosts agree.
        let focus_id = self.hosts[host].engine.snapshot().active_host;
        if let Some(f) = self.host_idx(focus_id) {
            let stayed = self.hosts[f]
                .engine
                .snapshot()
                .stay
                .is_some_and(|s| s.host == focus_id);
            let all_agree = self
                .hosts
                .iter()
                .all(|h| h.engine.snapshot().stay.map(|s| s.host) == stayed.then_some(focus_id));
            // A locked Windows computer keeps the cursor only until another one can take it.
            let takes_input = !(self.hosts[f].locked && self.hosts[f].os == Os::Windows);
            self.pinned_host = (stayed && all_agree && takes_input).then_some(f);
        } else {
            self.pinned_host = None;
        }
        Ok(())
    }

    fn exec_push_pinned(&mut self, driver: usize, fast: bool) -> Result<(), String> {
        let Some(p) = self.pinned_host else {
            return Ok(());
        };
        if self.hosts[p].asleep || self.hosts[driver].asleep || !self.active_faults.is_empty() {
            return Ok(());
        }
        // Only push with `p`'s own mouse or a grabbed mouse that actually drives `p` (an ungrabbed
        // independent peer's mouse moves its own cursor locally and is not pushing against `p`'s edges).
        let combine = self.hosts[driver].engine.snapshot().options.combine_devices;
        let pusher = if driver == p || (combine && self.hosts[driver].mock.is_grabbed()) {
            driver
        } else {
            p
        };

        // Re-confirm `p` is still pinned right before pushing.
        if !self.hosts[p].engine.snapshot().stay.is_some_and(|s| s.host == self.hosts[p].id) {
            self.pinned_host = None;
            return Ok(());
        }

        // Push hard left and right (beyond display width!) to try to force a crossing.
        let (steps, dx_per_step) = if fast { (6, 400.0) } else { (20, 100.0) };
        for dir in [1.0, -1.0] {
            for _ in 0..steps {
                self.hosts[pusher].mock.hid(dx_per_step * dir, 0.0);
                std::thread::sleep(Duration::from_millis(2));
                let active = self.hosts[p].engine.snapshot().active_host;
                if active != self.hosts[p].id {
                    if !self.links_held() {
                        // A lost link ends the pin: the others must get the cursor back.
                        self.pinned_host = None;
                        return Ok(());
                    }
                    return Err(format!(
                        "Stay here was CROSSED on host {p} (pushed by host {pusher}, fast={fast}): active became {:?}",
                        self.host_idx(active)
                    ));
                }
                if self.hosts[p].mock.is_grabbed() {
                    return Err(format!(
                        "Stay here host {p} became grabbed while pushed (pusher={pusher}, fast={fast})"
                    ));
                }
            }
        }
        // Wait briefly for any in-flight motion to settle and check again!
        std::thread::sleep(Duration::from_millis(60));
        if self.hosts[p].engine.snapshot().active_host != self.hosts[p].id
            || self.hosts[p].mock.is_grabbed()
        {
            if !self.links_held() {
                self.pinned_host = None;
                return Ok(());
            }
            return Err(format!(
                "Stay here crossed after push settled on host {p} (pusher={pusher}, fast={fast})"
            ));
        }
        self.stay_pushes_checked += 1;
        Ok(())
    }

    fn exec_emergency_release(
        &mut self,
        host: usize,
        physical_chord: bool,
    ) -> Result<(), String> {
        if self.hosts[host].asleep {
            return Ok(());
        }
        let was_grabbed = self.hosts[host].mock.is_grabbed();
        let host_id = self.hosts[host].id;
        // A host currently blocked by OS/injection refusal is already ungrabbed and passes all
        // local keys straight to its OS (`make_capture_sink` returns false while `input.blocked()`).
        let peer_sees_blocked = self.hosts.iter().enumerate().any(|(i, h)| {
            i != host
                && h.engine.snapshot().peers.iter().any(|p| {
                    p.id == host_id
                        && p.online
                        && p.input_status != seam_proto::InputAvailability::Available
                })
        }) || (self.hosts[host].locked && self.hosts[host].os == Os::Windows);

        let inj_before: Vec<usize> = self.hosts.iter().map(|h| h.mock.injected().len()).collect();
        let t0 = Instant::now();
        let chord_swallowed;
        let mut forgotten_emergency_mod = false;
        if physical_chord {
            let esc_already_down = self.hosts[host].hand_keys.contains(&hid::KEY_ESCAPE);
            let mut added = Vec::new();
            for &m in &HOTKEY_MODS {
                if self.hosts[host].forgotten_mods.contains(&m) {
                    forgotten_emergency_mod = true;
                }
                if !self.hosts[host].hand_keys.contains(&m) {
                    self.emit_key(host, m, true);
                    added.push(m);
                }
            }
            chord_swallowed = self.emit_key(host, hid::KEY_ESCAPE, true);
            if !chord_swallowed && !forgotten_emergency_mod && (was_grabbed || !peer_sees_blocked) {
                return Err(format!(
                    "Emergency release Ctrl+Alt+Shift+Esc on host {host} was NOT swallowed! (was_grabbed={was_grabbed})"
                ));
            }
            if !esc_already_down {
                self.emit_key(host, hid::KEY_ESCAPE, false);
            }
            for m in added.into_iter().rev() {
                self.emit_key(host, m, false);
            }
        } else {
            chord_swallowed = self.hosts[host].mock.emit(CapturedEvent::EmergencyRelease);
        }

        // Control must NEVER stay grabbed after emergency release (always <= 200 ms).
        let ungrabbed = wait_until(EMERGENCY_LIMIT, || !self.hosts[host].mock.is_grabbed());
        let took = t0.elapsed();
        if !ungrabbed && !forgotten_emergency_mod {
            return Err(format!(
                "EmergencyRelease on host {host} (physical={physical_chord}) did NOT ungrab within {EMERGENCY_LIMIT:?} (elapsed={took:?})"
            ));
        }
        if !chord_swallowed && (peer_sees_blocked || forgotten_emergency_mod) {
            return Ok(());
        }
        if !ungrabbed {
            // Seam does not know that one of the chord's modifiers is down (see `emit_key`), so
            // this was no chord for it: the cursor is elsewhere and the keys went there.
            return Ok(());
        }
        let mut took_focus =
            wait_until(EMERGENCY_LIMIT, || self.hosts[host].engine.snapshot().active_host == host_id);
        if !took_focus && self.hosts[host].engine.test_independent() && !self.hosts[host].mock.is_grabbed() {
            // Another computer's jump key or emergency release in the same instant: one of the two
            // claims wins everywhere, and this computer is just as free, with its own cursor. Now
            // that nothing is on its way, the same release must bring the focus here as well.
            self.log(format!("emergency release on host {host} met another claim, pressed again"));
            self.hosts[host].mock.emit(CapturedEvent::EmergencyRelease);
            took_focus =
                wait_until(EMERGENCY_LIMIT, || self.hosts[host].engine.snapshot().active_host == host_id);
        }
        if !took_focus {
            return Err(format!(
                "EmergencyRelease on host {host} (physical={physical_chord}) did NOT return active_host within {EMERGENCY_LIMIT:?} (active={:?}, \
                 swallowed={chord_swallowed}, was_grabbed={was_grabbed}, grabbed={}, independent={}, forgotten_mod={forgotten_emergency_mod})",
                self.host_idx(self.hosts[host].engine.snapshot().active_host),
                self.hosts[host].mock.is_grabbed(),
                self.hosts[host].engine.test_independent(),
            ));
        }
        if !wait_until(EMERGENCY_LIMIT, || self.hosts[host].engine.snapshot().stay.is_none()) {
            return Err(format!(
                "EmergencyRelease on host {host} did not clear Stay here!"
            ));
        }
        if physical_chord {
            std::thread::sleep(Duration::from_millis(25));
            for (i, h) in self.hosts.iter().enumerate() {
                let leaked = h
                    .mock
                    .injected_since(inj_before[i])
                    .into_iter()
                    .any(|(_, ev)| matches!(ev, InjectedEvent::Key { usage: hid::KEY_ESCAPE, .. }));
                if leaked {
                    return Err(format!(
                        "EmergencyRelease KEY_ESCAPE leaked to host {i}!"
                    ));
                }
            }
        }
        self.pinned_host = None;
        self.hosts[host].may_be_independent = true;
        self.hosts[host].emergency_locked = true;
        self.emergency_checks += 1;
        Ok(())
    }

    fn exec_availability(&mut self, host: usize, change: AvailChange) -> Result<(), String> {
        match change {
            AvailChange::Sleep(asleep) => {
                if asleep && self.hosts.iter().filter(|h| !h.asleep).count() <= 1 {
                    return Ok(());
                }
                if !self.hosts[host].hand_keys.is_empty() || !self.hosts[host].hand_buttons.is_empty() {
                    self.hosts[host].dropped_local_state = true;
                }
                let held: Vec<u16> = self.hosts[host].hand_keys.iter().copied().collect();
                self.hosts[host].forgotten_mods.extend(held);
                self.hosts[host].asleep = asleep;
                self.hosts[host].mock.block_input(InputBlock::System, asleep);
                self.hosts[host].may_be_independent = true;
                if asleep {
                    // Surviving hosts that take over via `repair_focus` set `independent = true`
                    // (`focus.rs:858`).
                    for h in &mut self.hosts {
                        h.may_be_independent = true;
                    }
                }
                if asleep && self.pinned_host == Some(host) {
                    self.pinned_host = None;
                }
                if asleep && self.active_faults.is_empty() {
                    let target_id = self.hosts[host].id;
                    let _ = wait_until(Duration::from_millis(400), || {
                        self.hosts.iter().enumerate().all(|(i, h)| {
                            i == host
                                || h.engine.snapshot().peers.iter().any(|p| {
                                    p.id == target_id
                                        && p.input_status != seam_proto::InputAvailability::Available
                                })
                        })
                    });
                } else {
                    std::thread::sleep(Duration::from_millis(60));
                }
            }
            AvailChange::Lock(locked) => {
                if !self.hosts[host].hand_keys.is_empty() || !self.hosts[host].hand_buttons.is_empty() {
                    self.hosts[host].dropped_local_state = true;
                }
                let held: Vec<u16> = self.hosts[host].hand_keys.iter().copied().collect();
                self.hosts[host].forgotten_mods.extend(held);
                self.hosts[host].locked = locked;
                self.hosts[host].mock.block_input(InputBlock::Lock, locked);
                self.hosts[host].may_be_independent = true;
                if locked && self.hosts[host].os == Os::Windows {
                    for h in &mut self.hosts {
                        h.may_be_independent = true;
                    }
                }
                // The pin ends with the lock on both systems, on a Mac too, where input goes on.
                if locked && self.pinned_host == Some(host) {
                    self.pinned_host = None;
                }
                std::thread::sleep(Duration::from_millis(60));
            }
            AvailChange::RejectNextEntry => {
                self.hosts[host].mock.reject_next_entry();
                self.hosts[host].reject_armed = true;
                for h in &mut self.hosts {
                    h.may_be_independent = true;
                }
                self.hosts[host].dropped_local_state = true;
                let held: Vec<u16> = self.hosts[host].hand_keys.iter().copied().collect();
                self.hosts[host].forgotten_mods.extend(held);
            }
        }
        Ok(())
    }

    fn exec_link_fault(&mut self, a: usize, b: usize, fault: NetFault) -> Result<(), String> {
        let (lo, hi) = (a.min(b), a.max(b));
        let Some((link, hi_is_a)) = self.link(hi, lo) else {
            return Ok(());
        };
        let _ = hi_is_a;
        match fault {
            NetFault::Clear => {
                link.set(|f| {
                    *f = Faults { tcp_backoff: true, ..Faults::default() };
                });
                self.active_faults.remove(&(lo, hi));
            }
            NetFault::Silence => {
                link.set(|f| f.silence(true));
                self.active_faults.insert((lo, hi));
                self.pinned_host = None;
                self.hosts[lo].may_be_independent = true;
                self.hosts[hi].may_be_independent = true;
            }
            NetFault::OneWayAtoB => {
                link.set(|f| {
                    f.a_to_b.tcp_closed = true;
                    f.a_to_b.udp_closed = true;
                });
                self.active_faults.insert((lo, hi));
                self.pinned_host = None;
                self.hosts[lo].may_be_independent = true;
                self.hosts[hi].may_be_independent = true;
            }
            NetFault::OneWayBtoA => {
                link.set(|f| {
                    f.b_to_a.tcp_closed = true;
                    f.b_to_a.udp_closed = true;
                });
                self.active_faults.insert((lo, hi));
                self.pinned_host = None;
                self.hosts[lo].may_be_independent = true;
                self.hosts[hi].may_be_independent = true;
            }
            NetFault::TcpStall => {
                link.set(|f| {
                    f.a_to_b.tcp_closed = true;
                    f.b_to_a.tcp_closed = true;
                });
                self.active_faults.insert((lo, hi));
                self.pinned_host = None;
                self.hosts[lo].may_be_independent = true;
                self.hosts[hi].may_be_independent = true;
            }
            NetFault::UdpBlock => {
                link.set(|f| {
                    f.a_to_b.udp_closed = true;
                    f.b_to_a.udp_closed = true;
                });
                self.active_faults.insert((lo, hi));
            }
            NetFault::UdpDupReorder => {
                link.set(|f| {
                    f.a_to_b.udp_dup = true;
                    f.a_to_b.udp_reorder = true;
                    f.b_to_a.udp_dup = true;
                    f.b_to_a.udp_reorder = true;
                });
                self.active_faults.insert((lo, hi));
            }
            NetFault::RadioAwdl => {
                link.set(|f| {
                    f.radio = Some(Radio {
                        start: Instant::now(),
                        session: 0..30_000,
                        long: 0..0,
                    });
                });
                self.active_faults.insert((lo, hi));
                self.hosts[lo].may_be_independent = true;
                self.hosts[hi].may_be_independent = true;
            }
            NetFault::Reset => {
                link.reset();
                self.pinned_host = None;
                self.hosts[lo].may_be_independent = true;
                self.hosts[hi].may_be_independent = true;
            }
            NetFault::MoveAddress => {
                // `hi` is side A (dialler), `lo` is side B (dialled).
                let new_addr = link.move_b();
                self.moved_addrs.insert((hi, lo), new_addr);
                self.hosts[hi]
                    .engine
                    .test_discover_peer(self.hosts[lo].id, vec![new_addr]);
                self.pinned_host = None;
                self.hosts[lo].may_be_independent = true;
                self.hosts[hi].may_be_independent = true;
            }
        }
        self.last_break = Some(Instant::now());
        Ok(())
    }

    fn exec_leave_and_return(
        &mut self,
        host: usize,
        leave_space: bool,
        downtime_ms: u16,
        jump_while_away: bool,
    ) -> Result<(), String> {
        if host == 0 || host >= self.hosts.len() {
            return Ok(());
        }
        self.last_break = Some(Instant::now());
        // Release any keys held on `host`'s own hand before shutting it down or leaving.
        let held_k: Vec<u16> = self.hosts[host].hand_keys.iter().copied().collect();
        for u in held_k {
            self.emit_key(host, u, false);
        }
        let held_b: Vec<Button> = self.hosts[host].hand_buttons.iter().copied().collect();
        for b in held_b {
            self.emit_button(host, b, false);
        }
        if self.pinned_host == Some(host) {
            self.pinned_host = None;
        }
        let target_id = self.hosts[host].id;
        let owner_addr = self.reach(host, 0);

        if leave_space {
            self.hosts[host].engine.leave_space();
        } else {
            let t0 = Instant::now();
            self.hosts[host].engine.shutdown();
            if t0.elapsed() > Duration::from_secs(8) {
                return Err(format!("shutdown of host {host} hung (> 8s)"));
            }
        }

        // Wait until owner sees `host` offline (bounded).
        let offline_wait = if self.config.timing == TimingMode::Product {
            Duration::from_secs(7)
        } else {
            Duration::from_secs(4)
        };
        let _ = wait_until(offline_wait, || {
            !self.hosts[0]
                .engine
                .snapshot()
                .peers
                .iter()
                .any(|p| p.id == target_id && p.online)
        });

        // While `host` is away, try jumping to its slot from host 0 -> MUST be refused! With another
        // key held it is not the jump key but typing, which may take the cursor (separate devices).
        if jump_while_away && self.hosts[0].hand_keys.is_empty() && !self.host_is_input_blocked(0) && self.active_faults.is_empty() {
            // A crossing made just before may still be on its way here.
            std::thread::sleep(self.link_settle());
            let active_before = self.hosts[0].engine.snapshot().active_host;
            if active_before != target_id {
                self.exec_jump_hotkey(0, JumpTarget::Slot(host + 1), 1)?;
                let active_after = self.hosts[0].engine.snapshot().active_host;
                if active_after == target_id {
                    return Err(format!("jump to absent host {host} moved focus to it!"));
                }
                if active_after != active_before && !leave_space {
                    // Leaving by shutdown must preserve jump_order so slot doesn't shift to neighbour!
                    return Err(format!(
                        "jump to offline host {host} landed on neighbour {:?} instead of being refused!",
                        self.host_idx(active_after)
                    ));
                }
            }
        }

        std::thread::sleep(Duration::from_millis(u64::from(downtime_ms)));

        if leave_space {
            // Rejoin via owner (clear faults on host-0 link if needed so join can succeed).
            let was_faulted = !self.active_faults.is_empty();
            if was_faulted {
                for a in 0..self.hosts.len() {
                    for b in a + 1..self.hosts.len() {
                        let _ = self.exec_link_fault(a, b, NetFault::Clear);
                    }
                }
            }
            self.hosts[host]
                .engine
                .join_space_at(&self.space_code, None, &[owner_addr])
                .map_err(|e| format!("rejoin host {host}: {e:?}"))?;
            // Reconnect third peer in 3-host mode.
            for other in 1..self.hosts.len() {
                if other == host {
                    continue;
                }
                let (dialler, dialled) = if host > other { (host, other) } else { (other, host) };
                let peer_addr = self.reach(dialler, dialled);
                let _ = self.hosts[dialler]
                    .engine
                    .connect_manual(&peer_addr.to_string());
                self.hosts[dialler]
                    .engine
                    .test_discover_peer(self.hosts[dialled].id, vec![peer_addr]);
            }
        } else {
            // Restart engine from the SAME config dir, with fresh MockPlatform on same bind_addr!
            let shape = match self.config.link_mode {
                LinkMode::Delayed { delay_ms, .. } => {
                    Some(LinkShape::Delayed(Duration::from_millis(delay_ms)))
                }
                LinkMode::Bursts => {
                    Some(LinkShape::Bursts(Instant::now() - Duration::from_millis(300)))
                }
                LinkMode::Clean | LinkMode::FaultRelay => None,
            };
            let (mock, backend) = MockPlatform::with_os(
                self.hosts[host].os,
                displays_for(host, self.hosts[host].displays_config),
            );
            mock.set_os_pointer_model(self.hosts[host].model);
            mock.set_cursor_pos(host as u32 + 1, W / 2.0, H / 2.0);
            let opts = Self::engine_opts(
                &self.config,
                self.hosts[host].id,
                host,
                self.hosts[host].addr,
                shape,
            );
            let engine = Engine::start_with_backend(self.hosts[host].dir.clone(), backend, opts)
                .map_err(|e| format!("restart host {host}: {e}"))?;
            // Old host OS state ended with the process; clear local_keys/buttons & start fresh.
            self.hosts[host].mock = mock;
            self.hosts[host].engine = engine;
            self.hosts[host].local_keys.clear();
            self.hosts[host].local_buttons.clear();
            self.hosts[host].asleep = false;
            self.hosts[host].locked = false;
            self.hosts[host].reject_armed = false;
            self.hosts[host].dropped_local_state = false;
            // Announce peers to/from restarted host (like mDNS on restart).
            for other in 0..self.hosts.len() {
                if other == host {
                    continue;
                }
                let (dialler, dialled) = if host > other { (host, other) } else { (other, host) };
                let peer_addr = self.reach(dialler, dialled);
                self.hosts[dialler]
                    .engine
                    .test_discover_peer(self.hosts[dialled].id, vec![peer_addr]);
            }
        }

        // Restarted/rejoined computers start independent until deliberate crossing/call/jump.
        self.hosts[host].may_be_independent = true;
        self.hosts[host].emergency_locked = false;
        self.canonical_layout = false;
        for i in 0..self.hosts.len() {
            if i != host {
                self.hosts[i].may_be_independent = true;
            }
        }
        Ok(())
    }

    fn exec_monitor_change(&mut self, host: usize, cfg: MonitorConfig) -> Result<(), String> {
        let displays = displays_for(host, cfg);
        self.hosts[host].displays_config = cfg;
        self.hosts[host].mock.set_displays(displays);
        self.canonical_layout = false;
        std::thread::sleep(Duration::from_millis(60));
        Ok(())
    }

    /// Cleanly settle the Space after all actions and verify EVERY end-of-script invariant!
    fn verify_final_invariants(&mut self) -> Result<(), String> {
        // 1. Restore all links and wake/unlock all hosts.
        for a in 0..self.hosts.len() {
            for b in a + 1..self.hosts.len() {
                let _ = self.exec_link_fault(a, b, NetFault::Clear);
            }
        }
        let any_reject_armed = self.hosts.iter().any(|h| h.reject_armed);
        for i in 0..self.hosts.len() {
            self.hosts[i].mock.clear_reject_entry();
            self.hosts[i].reject_armed = false;
            if any_reject_armed {
                self.hosts[i].may_be_independent = true;
            }
            if (self.hosts[i].asleep || self.hosts[i].locked)
                && !(self.hosts[i].hand_keys.is_empty() && self.hosts[i].hand_buttons.is_empty())
            {
                // As in `exec_availability`: a wake forgets what was held, and the release of a
                // key pressed for another computer then reaches this one.
                self.hosts[i].dropped_local_state = true;
            }
            if self.hosts[i].asleep {
                self.hosts[i].asleep = false;
                self.hosts[i].may_be_independent = true;
                self.hosts[i].mock.block_input(InputBlock::System, false);
            }
            if self.hosts[i].locked {
                self.hosts[i].locked = false;
                self.hosts[i].may_be_independent = true;
                self.hosts[i].mock.block_input(InputBlock::Lock, false);
            }
        }

        // 2. Release every key & button still held by any hand.
        self.release_all_hands();

        // 3. Re-announce peers so reconnects don't wait out long backoff pauses when FaultRelay ran.
        for lo in 0..self.hosts.len() {
            for hi in lo + 1..self.hosts.len() {
                let addr = self.reach(hi, lo);
                self.hosts[hi]
                    .engine
                    .test_discover_peer(self.hosts[lo].id, vec![addr]);
            }
        }

        // 3b. Wait for what the relays still hold of the control streams. A stream that stood
        // still does not move the moment its path is open: what was sent into it arrives with
        // the sender's next retransmission (0.3, 0.9, 2.1, 4.5 s after the first sending), or
        // not at all when a computer gives the link up first (1.5 peer timeouts without the
        // stream) and lets go of everything it held for the other one. A release can be in
        // there: one the hand made, or one Seam made because a computer was locked. A modifier
        // or a button stays down on the other computer until then, which is the product's rule
        // (only keys that repeat are let go earlier), so "nothing is left held" is asked after
        // it. Looking 0.25 s after `Clear` called such a key stuck (short-suite seed 107).
        if !wait_until(STREAM_DELIVERY_LIMIT, || {
            self.links.iter().all(|(_, _, link)| !link.stream_in_flight())
        }) {
            return Err(format!(
                "INVARIANT (no hang / stream): a relay still holds control stream data {STREAM_DELIVERY_LIMIT:?} after its link was opened"
            ));
        }

        // 4. Wait for full mesh reconnection on UDP AND peer availability (bounded -> catches hangs!).
        let reconnect_limit = if self.config.timing == TimingMode::Product {
            Duration::from_secs(20)
        } else {
            Duration::from_secs(10)
        };
        if !wait_until(reconnect_limit, || {
            self.all_connected("udp")
                && self.hosts.iter().all(|h| {
                    h.engine.snapshot().peers.iter().all(|p| {
                        p.online && p.input_status == seam_proto::InputAvailability::Available
                    })
                })
        }) {
            let status: Vec<String> = self
                .hosts
                .iter()
                .enumerate()
                .map(|(i, h)| {
                    let s = h.engine.snapshot();
                    let peers: Vec<_> = s
                        .peers
                        .iter()
                        .map(|p| {
                            (
                                self.host_idx(p.id),
                                p.online,
                                p.link.as_ref().map(|l| l.transport.clone()),
                            )
                        })
                        .collect();
                    format!("h{i}: active={:?} peers={peers:?}", self.host_idx(s.active_host))
                })
                .collect();
            return Err(format!(
                "INVARIANT (no hang / reconnect): hosts did not reconnect on udp within {reconnect_limit:?}: {}",
                status.join(" | ")
            ));
        }

        // 5. Wait for focus and grabs to settle: until active_host agrees across all hosts and
        // stays quiet. (What a stalled stream held has arrived by now: step 3b.)
        let settle_deadline = Instant::now()
            + if self.config.link_mode == LinkMode::FaultRelay {
                Duration::from_secs(10)
            } else {
                Duration::from_secs(6)
            };
        let quiet = self.quiet_duration().max(Duration::from_millis(250));
        let mut last = self.fingerprint();
        let mut since = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(10));
            let now = self.fingerprint();
            let agreed = now.iter().all(|s| s.active == now[0].active);
            let stay_agreed = {
                let s0 = self.hosts[0].engine.snapshot().stay.map(|s| s.host);
                self.hosts
                    .iter()
                    .all(|h| h.engine.snapshot().stay.map(|s| s.host) == s0)
            };
            if now != last || !agreed || !stay_agreed {
                last = now;
                since = Instant::now();
            } else if since.elapsed() >= quiet {
                break;
            }
            if Instant::now() >= settle_deadline {
                break;
            }
        }

        let mut failures = Vec::new();

        // -------------------------------------------------------------------
        // INVARIANT A: Exactly one computer has the cursor (and Stay agreement)
        // -------------------------------------------------------------------
        let snaps: Vec<Snapshot> = self.hosts.iter().map(|h| h.engine.snapshot()).collect();
        let active_set: BTreeSet<Uuid> = snaps.iter().map(|s| s.active_host).collect();
        if active_set.len() != 1 {
            failures.push(format!(
                "INVARIANT (one cursor): hosts disagree on active_host: {:?}",
                snaps.iter().map(|s| self.host_idx(s.active_host)).collect::<Vec<_>>()
            ));
        } else {
            let active_id = *active_set.iter().next().unwrap();
            let Some(active_idx) = self.host_idx(active_id) else {
                failures.push(format!(
                    "INVARIANT (one cursor): active_host {active_id} is not one of the hosts"
                ));
                return Err(format!("{}\n{}", failures.join("\n"), self.beliefs()));
            };
            if self.hosts[active_idx].mock.is_grabbed() {
                failures.push(format!(
                    "INVARIANT (one cursor): active_host {active_idx} is GRABBED (no computer shows cursor!)"
                ));
            }
            for (i, host) in self.hosts.iter().enumerate() {
                if i == active_idx {
                    continue;
                }
                let grabbed = host.mock.is_grabbed();
                // A computer that lost a link keeps its own devices, whenever it noticed the loss.
                let parted = self.last_break.is_some() && host.engine.test_independent();
                if !grabbed && !host.may_be_independent && !parted {
                    failures.push(format!(
                        "INVARIANT (one cursor): host {i} is UNGRABBED while active_host is {active_idx} (and host {i} was never independent!)"
                    ));
                }
                if grabbed && !host.mock.cursor_parked() {
                    failures.push(format!(
                        "INVARIANT (one cursor): host {i} is grabbed but its cursor is not parked"
                    ));
                }
            }
            // Cursor display ID on active host must exist in its current display list!
            let cur_disp = self.hosts[active_idx].mock.cursor_pos().0;
            let valid_disps: Vec<u32> =
                self.hosts[active_idx].mock.displays().iter().map(|d| d.id).collect();
            if !valid_disps.contains(&cur_disp) {
                failures.push(format!(
                    "INVARIANT (valid display): active host {active_idx} cursor on missing display {cur_disp} (valid: {valid_disps:?})"
                ));
            }
            // Stay-here agreement: all hosts agree on `stay`, and if Some(s), s.host == active_id!
            let stays: Vec<Option<Uuid>> = snaps.iter().map(|s| s.stay.map(|st| st.host)).collect();
            if stays.iter().any(|s| *s != stays[0]) {
                failures.push(format!(
                    "INVARIANT (Stay here agreement): hosts disagree on stay: {:?}",
                    stays
                        .iter()
                        .map(|s| s.and_then(|id| self.host_idx(id)))
                        .collect::<Vec<_>>()
                ));
            }
            if let Some(stay_id) = stays[0] {
                if stay_id != active_id {
                    failures.push(format!(
                        "INVARIANT (Stay here): stay is on {:?}, but active_host is {active_idx}!",
                        self.host_idx(stay_id)
                    ));
                }
            }
        }

        // -------------------------------------------------------------------
        // INVARIANT B: No key or button is held anywhere that the hand does not hold
        // -------------------------------------------------------------------
        for (i, h) in self.hosts.iter().enumerate() {
            let mut key_balance: BTreeMap<u16, i32> = BTreeMap::new();
            let mut btn_balance: BTreeMap<Button, i32> = BTreeMap::new();
            let mut local_key_set: BTreeSet<u16> = BTreeSet::new();
            let mut local_btn_set: BTreeSet<Button> = BTreeSet::new();

            // Merge local (!swallowed) and injected events chronologically.
            #[derive(Debug)]
            enum OsEv {
                Key { usage: u16, down: bool, local: bool },
                Btn { button: Button, down: bool, local: bool },
            }
            let mut stream: Vec<(Instant, OsEv)> = Vec::new();
            for &(at, usage, down) in &h.local_keys {
                stream.push((at, OsEv::Key { usage, down, local: true }));
            }
            for &(at, button, down) in &h.local_buttons {
                stream.push((at, OsEv::Btn { button, down, local: true }));
            }
            for (at, ev) in h.mock.injected_since(0) {
                match ev {
                    InjectedEvent::Key { usage, down } => {
                        stream.push((at, OsEv::Key { usage, down, local: false }));
                    }
                    InjectedEvent::Button { button, down } => {
                        stream.push((at, OsEv::Btn { button, down, local: false }));
                    }
                    _ => {}
                }
            }
            stream.sort_by_key(|(at, _)| *at);

            let mut held_keys: BTreeSet<u16> = BTreeSet::new();
            let mut held_btns: BTreeSet<Button> = BTreeSet::new();
            // Seam let go of a key the hand still held (the cursor left with a jump key), and the
            // cursor was back before the hand let go too: that second release changes nothing.
            let mut let_go: BTreeSet<u16> = BTreeSet::new();
            for (_, ev) in &stream {
                match *ev {
                    OsEv::Key { usage, down, local } => {
                        let balance = key_balance.entry(usage).or_default();
                        let again = !down && local && let_go.contains(&usage) && *balance == 0;
                        if !again {
                            *balance += if down { 1 } else { -1 };
                        }
                        if !down && !local { let_go.insert(usage); } else { let_go.remove(&usage); }
                        if local {
                            if down {
                                local_key_set.insert(usage);
                            } else {
                                local_key_set.remove(&usage);
                            }
                        }
                        if down {
                            held_keys.insert(usage);
                        } else {
                            held_keys.remove(&usage);
                            local_key_set.remove(&usage);
                        }
                    }
                    OsEv::Btn { button, down, local } => {
                        *btn_balance.entry(button).or_default() += if down { 1 } else { -1 };
                        if local {
                            if down {
                                local_btn_set.insert(button);
                            } else {
                                local_btn_set.remove(&button);
                            }
                        }
                        if down {
                            held_btns.insert(button);
                        } else {
                            held_btns.remove(&button);
                            local_btn_set.remove(&button);
                        }
                    }
                }
            }

            let key_history = |of: &[(u16, i32)]| -> Vec<String> {
                stream
                    .iter()
                    .filter_map(|(at, ev)| match *ev {
                        OsEv::Key { usage, down, local } if of.iter().any(|(u, _)| *u == usage) => Some(format!(
                            "{}ms {} {:02X} {}",
                            at.saturating_duration_since(self.start_time).as_millis(),
                            if local { "loc" } else { "inj" },
                            usage,
                            if down { "D" } else { "U" }
                        )),
                        _ => None,
                    })
                    .collect()
            };

            // Check strictly: NOTHING stuck down (neither in set nor positive net count)!
            let stuck_keys: Vec<(u16, i32)> = key_balance
                .iter()
                .filter(|&(&u, &bal)| {
                    let twice = self.remapped_while_held && seam_proto::keymap::is_modifier(u);
                    (bal > 0 && !twice) || held_keys.contains(&u)
                })
                .map(|(&u, &b)| (u, b))
                .collect();
            if !stuck_keys.is_empty() {
                let history = key_history(&stuck_keys);
                failures.push(format!(
                    "INVARIANT (no stuck keys): host {i} ({:?}) has keys LEFT HELD: {stuck_keys:02X?} (held_set={held_keys:02X?}) history={history:?}",
                    h.os
                ));
            }
            let stuck_btns: Vec<(Button, i32)> = btn_balance
                .iter()
                .filter(|&(&b, &bal)| bal > 0 || held_btns.contains(&b))
                .map(|(&b, &bal)| (b, bal))
                .collect();
            if !stuck_btns.is_empty() {
                let history: Vec<String> = stream
                    .iter()
                    .filter_map(|(at, ev)| match *ev {
                        OsEv::Btn { button, down, local }
                            if stuck_btns.iter().any(|(b, _)| *b == button) =>
                        {
                            Some(format!(
                                "{}ms {} {:?} {}",
                                at.saturating_duration_since(self.start_time).as_millis(),
                                if local { "loc" } else { "inj" },
                                button,
                                if down { "D" } else { "U" }
                            ))
                        }
                        _ => None,
                    })
                    .collect();
                failures.push(format!(
                    "INVARIANT (no stuck buttons): host {i} ({:?}) has buttons LEFT HELD: {stuck_btns:?} (held_set={held_btns:?}) history={history:?}",
                    h.os
                ));
            }
            // Also check for negative balance (more releases than presses) when host didn't drop
            // local state across sleep/lock and didn't run combine_devices=false FocusTake replay
            // (where an immediate physical release racing a FocusGrant replay can emit a harmless
            // local Up followed by the replayed Down+Up, leaving `held_set` empty).
            if !h.dropped_local_state && self.config.combine_devices {
                let extra_key_ups: Vec<(u16, i32)> = key_balance
                    .iter()
                    .filter(|(_, &bal)| bal < 0)
                    .map(|(&u, &b)| (u, b))
                    .collect();
                if !extra_key_ups.is_empty() {
                    failures.push(format!(
                        "INVARIANT (key balance): host {i} ({:?}) had extra key releases: {extra_key_ups:?} history={:?}",
                        h.os, key_history(&extra_key_ups)
                    ));
                }
                let extra_btn_ups: Vec<(Button, i32)> = btn_balance
                    .iter()
                    .filter(|(_, &bal)| bal < 0)
                    .map(|(&b, &bal)| (b, bal))
                    .collect();
                if !extra_btn_ups.is_empty() {
                    failures.push(format!(
                        "INVARIANT (button balance): host {i} ({:?}) had extra button releases: {extra_btn_ups:?}",
                        h.os
                    ));
                }
            }
        }

        // -------------------------------------------------------------------
        // INVARIANT C: No runaway clipboard echo loop
        // -------------------------------------------------------------------
        if self.clipboard_copies > 0 {
            let max_writes = self.clipboard_copies * 4 + 12;
            for (i, h) in self.hosts.iter().enumerate() {
                let wc = h.mock.clipboard().write_count();
                if wc > max_writes {
                    failures.push(format!(
                        "INVARIANT (clipboard): host {i} saw {wc} clipboard writes for {} copies (possible echo loop)",
                        self.clipboard_copies
                    ));
                }
            }
        }

        // -------------------------------------------------------------------
        // INVARIANT D: No zombie peer links / leaked connections
        // -------------------------------------------------------------------
        let expected_peers = self.hosts.len() - 1;
        // One may be gone this moment: the far end of a link that was silent for long is told late.
        wait_until(Duration::from_secs(10), || {
            self.hosts.iter().all(|h| h.engine.test_net_counts().0 == expected_peers)
        });
        for (i, h) in self.hosts.iter().enumerate() {
            let (peers, _udp, _diallers) = h.engine.test_net_counts();
            if peers != expected_peers {
                failures.push(format!(
                    "INVARIANT (net hygiene): host {i} has {peers} peer links, expected {expected_peers}"
                ));
            }
        }

        // -------------------------------------------------------------------
        // INVARIANT E: Any independent host can cleanly re-unify the Space via a jump key!
        // -------------------------------------------------------------------
        if failures.is_empty() {
            let active_idx = self.host_idx(snaps[0].active_host).unwrap();
            let free: Vec<usize> = (0..self.hosts.len())
                .filter(|i| !self.hosts[*i].mock.is_grabbed())
                .collect();
            if free.len() > 1 {
                // The computer with the cursor takes it again when it used its own emergency release
                // too: refusing here hid the cursor on the jumping computer for good (0.8.0 on).
                // A link with faults can still be given up now, for the silence before: the jump
                // sent over it is then taken back by a repair, and the user jumps again.
                let attempts = if self.config.link_mode == LinkMode::FaultRelay { 3 } else { 1 };
                for attempt in 1..=attempts {
                    let active_id = self.hosts[0].engine.snapshot().active_host;
                    let active_idx = self.host_idx(active_id).unwrap_or(active_idx);
                    let free: Vec<usize> = (0..self.hosts.len())
                        .filter(|i| !self.hosts[*i].mock.is_grabbed())
                        .collect();
                    // Re-unify by having each extra independent host jump to active_id using its
                    // actual slot in `jump_order`.
                    let mut reunify_notes = Vec::new();
                    for &ind in &free {
                        if ind == active_idx {
                            continue;
                        }
                        let mut cues = self.hosts[ind].engine.subscribe();
                        while cues.try_recv().is_ok() {}
                        let order = self.hosts[ind].engine.snapshot().jump_order;
                        let Some(pos) = order.iter().position(|id| *id == active_id) else {
                            failures.push(format!(
                                "INVARIANT (re-unify): active host {active_idx} missing from host {ind}'s jump_order: {:?}",
                                order.iter().map(|id| self.host_idx(*id)).collect::<Vec<_>>()
                            ));
                            continue;
                        };
                        let ep_before = self.hosts[ind].engine.test_focus_epoch();
                        let (swallowed, _) = self.press_hotkey(ind, JumpTarget::Slot(pos + 1).key());
                        let ep_after = self.hosts[ind].engine.test_focus_epoch();
                        let mut got_cues = Vec::new();
                        while let Ok(ev) = cues.try_recv() {
                            if let EngineEvent::Cue { code, host } = ev {
                                got_cues.push((code, host.and_then(|id| self.host_idx(id))));
                            }
                        }
                        reunify_notes.push(format!(
                            "ind={ind} slot={} swallowed={swallowed} epoch={ep_before}->{ep_after} cues={got_cues:?} order={:?}",
                            pos + 1,
                            order.iter().map(|id| self.host_idx(*id)).collect::<Vec<_>>()
                        ));
                        if !swallowed {
                            failures.push(format!(
                                "INVARIANT (re-unify): independent host {ind} did not swallow jump hotkey ({reunify_notes:?})"
                            ));
                        }
                    }
                    if !failures.is_empty() {
                        break;
                    }
                    match self.settle_strict(Duration::from_secs(5)) {
                        Ok(_) => break,
                        Err(_) if attempt < attempts => {}
                        Err(e) => failures.push(format!("INVARIANT (re-unify): {e} | {reunify_notes:?}")),
                    }
                }
            }
        }

        if failures.is_empty() {
            Ok(())
        } else {
            Err(format!("{}\n{}", failures.join("\n"), self.beliefs()))
        }
    }

    fn stop(self) -> Result<(), String> {
        let mut slow = None;
        for (i, h) in self.hosts.iter().enumerate() {
            let t0 = Instant::now();
            h.engine.shutdown();
            if t0.elapsed() > Duration::from_secs(8) {
                slow = Some(format!("shutdown of host {i} took {:?}", t0.elapsed()));
            }
        }
        let had_links = !self.links.is_empty();
        drop(self.links);
        if had_links {
            // Let FaultLink's UDP threads exit their 50 ms read timeout and close sockets cleanly.
            std::thread::sleep(Duration::from_millis(65));
        }
        for h in &self.hosts {
            let _ = std::fs::remove_dir_all(&h.dir);
        }
        match slow {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

struct RunOutcome {
    result: Result<(), String>,
    handover_races: usize,
    clean_moves_checked: usize,
    clean_typing_checked: usize,
    stay_pushes_checked: usize,
    emergency_checks: usize,
    jump_back_checks: usize,
    trace: Vec<String>,
}

fn run_script(script: &Script) -> RunOutcome {
    let mut rig = match StressRig::start(&script.config) {
        Ok(r) => r,
        Err(e) => {
            return RunOutcome {
                result: Err(e),
                handover_races: 0,
                clean_moves_checked: 0,
                clean_typing_checked: 0,
                stay_pushes_checked: 0,
                emergency_checks: 0,
                jump_back_checks: 0,
                trace: Vec::new(),
            };
        }
    };

    let mut err: Option<String> = None;
    for (idx, action) in script.actions.iter().enumerate() {
        if let Err(e) = rig.execute(idx, action) {
            err = Some(format!("at action #{idx} ({action:?}): {e}"));
            break;
        }
    }

    // Always run final invariant verification unless an action already failed mid-script
    // (if an action failed mid-script, still clean up safely).
    if err.is_none() {
        if let Err(e) = rig.verify_final_invariants() {
            err = Some(e);
        }
    }

    let handover_races = rig.handover_races;
    let clean_moves_checked = rig.clean_moves_checked;
    let clean_typing_checked = rig.clean_typing_checked;
    let stay_pushes_checked = rig.stay_pushes_checked;
    let emergency_checks = rig.emergency_checks;
    let jump_back_checks = rig.jump_back_checks;
    let trace = std::mem::take(&mut rig.trace);
    if let Err(stop_err) = rig.stop() {
        if err.is_none() {
            err = Some(stop_err);
        }
    }

    RunOutcome {
        result: match err {
            Some(e) => Err(e),
            None => Ok(()),
        },
        handover_races,
        clean_moves_checked,
        clean_typing_checked,
        stay_pushes_checked,
        emergency_checks,
        jump_back_checks,
        trace,
    }
}

// ---------------------------------------------------------------------------
// Delta-debugging script shrinker
// ---------------------------------------------------------------------------

fn error_tag(err: &str) -> Option<&str> {
    if err.starts_with("INVARIANT (") {
        err.split(':').next()
    } else {
        None
    }
}

fn shrink_script(script: &Script, budget: Duration) -> (Script, String) {
    if env_u64("SEAM_STRESS_SHRINK") == Some(0) {
        return (script.clone(), "not shortened".into());
    }
    let start = Instant::now();
    let mut best = script.clone();
    let mut best_err = match run_script(&best).result {
        Err(e) => e,
        Ok(()) => return (best, "(did not reproduce on first shrink replay)".into()),
    };
    let want_tag = error_tag(&best_err).map(str::to_string);
    let matches_target = |e: &str| match &want_tag {
        Some(tag) => e.starts_with(tag),
        None => true,
    };

    // Pass 1: Binary chunk removal (ddmin).
    let mut n = 2usize;
    while best.actions.len() >= 2 && start.elapsed() < budget {
        let chunk_size = best.actions.len().div_ceil(n);
        let mut shrunk = false;
        let mut i = 0;
        while i < best.actions.len() && start.elapsed() < budget {
            let end = (i + chunk_size).min(best.actions.len());
            let mut cand_actions = Vec::with_capacity(best.actions.len() - (end - i));
            cand_actions.extend_from_slice(&best.actions[..i]);
            cand_actions.extend_from_slice(&best.actions[end..]);
            let cand = Script { config: best.config.clone(), actions: cand_actions };
            if let Err(e) = run_script(&cand).result {
                if matches_target(&e) {
                    best = cand;
                    best_err = e;
                    n = n.saturating_sub(1).max(2);
                    shrunk = true;
                    break;
                }
            }
            i = end;
        }
        if !shrunk {
            if n >= best.actions.len() {
                break;
            }
            n = (n * 2).min(best.actions.len());
        }
    }

    // Pass 2: Single-action removal from back to front.
    let mut idx = best.actions.len();
    while idx > 0 && start.elapsed() < budget {
        idx -= 1;
        let mut cand_actions = best.actions.clone();
        cand_actions.remove(idx);
        let cand = Script { config: best.config.clone(), actions: cand_actions };
        if let Err(e) = run_script(&cand).result {
            if matches_target(&e) {
                best = cand;
                best_err = e;
            }
        }
    }

    (best, best_err)
}

fn format_failure_report(
    seed: u64,
    orig: &Script,
    orig_err: &str,
    shrunk: &Script,
    shrunk_err: &str,
    trace: &[String],
) -> String {
    let mut out = String::new();
    out.push_str(&format!("\n================ STRESS FAILURE (seed={seed}) ================\n"));
    out.push_str(&format!("Config: {:?}\n", orig.config));
    out.push_str(&format!("Original script length: {} actions\n", orig.actions.len()));
    out.push_str(&format!("Original error:\n{orig_err}\n"));
    out.push_str(&format!(
        "\nShortened script ({} actions) still failing with:\n{shrunk_err}\n",
        shrunk.actions.len()
    ));
    for (i, act) in shrunk.actions.iter().enumerate() {
        out.push_str(&format!("  {i:>2}: {act:?}\n"));
    }
    if !trace.is_empty() {
        let tail = trace.len().saturating_sub(30);
        out.push_str("\nLast trace lines (original run):\n");
        for line in &trace[tail..] {
            out.push_str(&format!("  {line}\n"));
        }
    }
    out.push_str("=============================================================\n");
    out
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Short random stress suite in the normal `cargo test` run (target: under ~60 s).
/// Covers 2 and 3 computers, clean/delayed/bursty links and FaultRelay, mixed OSes,
/// shortcuts ("By meaning"), jump keys, Stay here, clipboard, monitors, leave/return,
/// and emergency release. Set `SEAM_STRESS_SEED=<n>` to replay one seed of the long run, or
/// `SEAM_STRESS_SHORT_SEED=<n>` (with `SEAM_STRESS_REPEAT=<times>`) for one of the seeds below.
#[test]
fn random_stress_short() {
    if let Some(seed) = env_u64("SEAM_STRESS_SEED") {
        let script = generate_script(seed, None);
        let outcome = run_script(&script);
        if let Err(err) = outcome.result {
            let (shrunk, shrunk_err) = shrink_script(&script, Duration::from_secs(45));
            panic!(
                "{}",
                format_failure_report(seed, &script, &err, &shrunk, &shrunk_err, &outcome.trace)
            );
        }
        return;
    }

    // 8 curated deterministic seeds covering every profile and 2/3-host topology in ~25-45 s.
    let plan: [(u64, ScriptProfile); 8] = [
        (101, ScriptProfile::Clean),
        (102, ScriptProfile::Clean),
        (103, ScriptProfile::FastFault),
        (104, ScriptProfile::FastFault),
        (105, ScriptProfile::Clean),
        (106, ScriptProfile::FastFault),
        (107, ScriptProfile::FastFault),
        (108, ScriptProfile::Clean),
    ];

    let only = env_u64("SEAM_STRESS_SHORT_SEED");
    let repeat = env_u64("SEAM_STRESS_REPEAT").unwrap_or(1).max(1);
    if let Some(only) = only {
        assert!(
            plan.iter().any(|(seed, _)| *seed == only),
            "SEAM_STRESS_SHORT_SEED={only} is not a seed of the short suite: {:?}",
            plan.map(|(seed, _)| seed)
        );
    }

    let suite_start = Instant::now();
    let mut total_actions = 0usize;
    let mut total_handover_races = 0usize;
    let mut played = 0usize;

    for (seed, profile) in plan {
        if only.is_some_and(|only| only != seed) {
            continue;
        }
        let mut script = generate_script(seed, Some(profile));
        // Keep short suite snappy (~22 actions per seed) so all 8 seeds stay comfortably under 60s.
        script.actions.truncate(22);
        for _ in 0..repeat {
            played += 1;
            total_actions += script.actions.len();
            let t0 = Instant::now();
            let outcome = run_script(&script);
            total_handover_races += outcome.handover_races;
            if let Err(err) = outcome.result {
                let (shrunk, shrunk_err) = shrink_script(&script, Duration::from_secs(45));
                panic!(
                    "{}\nPlay this script alone: SEAM_STRESS_SHORT_SEED={seed}, with SEAM_STRESS_REPEAT=<times> \
                     (SEAM_STRESS_SEED={seed} is another script).",
                    format_failure_report(seed, &script, &err, &shrunk, &shrunk_err, &outcome.trace)
                );
            }
            eprintln!(
                "stress-short | seed={seed} hosts={} {:?} actions={} ok in {:.2}s (handover_races={})",
                script.config.hosts,
                script.config.link_mode,
                script.actions.len(),
                t0.elapsed().as_secs_f64(),
                outcome.handover_races
            );
        }
    }

    eprintln!(
        "stress-short | {played} scripts, {total_actions} actions, {total_handover_races} handover races skipped, elapsed {:.1}s",
        suite_start.elapsed().as_secs_f64()
    );
}

/// Long random stress run behind `#[ignore]`.
///
/// Control via:
/// - `SEAM_STRESS_SCRIPTS`: number of scripts (default 120)
/// - `SEAM_STRESS_START_SEED`: starting seed (default 1)
/// - `SEAM_STRESS_SEED`: single seed replay
/// - `SEAM_STRESS_MINUTES`: minimum wall-clock minutes to run (overrides script count ceiling if
///   the script count finishes early)
/// - `SEAM_STRESS_FAIL_FAST=1`: panic on first failure after shrinking
#[test]
#[ignore]
fn random_stress_long() {
    let start_seed = env_u64("SEAM_STRESS_START_SEED").unwrap_or(1);
    let single_seed = env_u64("SEAM_STRESS_SEED");
    let target_scripts = if single_seed.is_some() {
        1
    } else {
        env_u64("SEAM_STRESS_SCRIPTS").unwrap_or(120)
    };
    let min_minutes = env_u64("SEAM_STRESS_MINUTES").unwrap_or(0);
    let fail_fast = std::env::var("SEAM_STRESS_FAIL_FAST").ok().as_deref() == Some("1");

    let suite_start = Instant::now();
    let min_duration = Duration::from_secs(min_minutes * 60);

    let mut seed = single_seed.unwrap_or(start_seed);
    let mut ran = 0u64;
    let mut total_actions = 0usize;
    let mut total_handover_races = 0usize;
    let mut total_clean_moves = 0usize;
    let mut total_clean_typing = 0usize;
    let mut total_stay_pushes = 0usize;
    let mut total_emergencies = 0usize;
    let mut total_jump_backs = 0usize;
    let mut reports: Vec<String> = Vec::new();

    while ran < target_scripts || suite_start.elapsed() < min_duration {
        let script = generate_script(seed, None);
        total_actions += script.actions.len();
        let t0 = Instant::now();
        let outcome = run_script(&script);
        total_handover_races += outcome.handover_races;
        total_clean_moves += outcome.clean_moves_checked;
        total_clean_typing += outcome.clean_typing_checked;
        total_stay_pushes += outcome.stay_pushes_checked;
        total_emergencies += outcome.emergency_checks;
        total_jump_backs += outcome.jump_back_checks;
        ran += 1;
        let elapsed_s = t0.elapsed().as_secs_f64();
        let total_min = suite_start.elapsed().as_secs_f64() / 60.0;

        match outcome.result {
            Ok(()) => {
                eprintln!(
                    "stress-long | #{ran} seed={seed} hosts={} os={:?} {:?}/{:?} combine={} actions={} OK ({elapsed_s:.1}s, total {total_min:.2}m, cm={} ct={} sp={} em={} jb={} hr={})",
                    script.config.hosts,
                    script.config.oses,
                    script.config.timing,
                    script.config.link_mode,
                    script.config.combine_devices,
                    script.actions.len(),
                    outcome.clean_moves_checked,
                    outcome.clean_typing_checked,
                    outcome.stay_pushes_checked,
                    outcome.emergency_checks,
                    outcome.jump_back_checks,
                    outcome.handover_races
                );
            }
            Err(err) => {
                eprintln!(
                    "stress-long | #{ran} seed={seed} FAILED ({elapsed_s:.1}s, total {total_min:.2}m): {err}"
                );
                let (shrunk, shrunk_err) = shrink_script(&script, Duration::from_secs(60));
                let report = format_failure_report(
                    seed,
                    &script,
                    &err,
                    &shrunk,
                    &shrunk_err,
                    &outcome.trace,
                );
                eprintln!("{report}");
                reports.push(report);
                if fail_fast {
                    break;
                }
            }
        }
        seed = seed.wrapping_add(1);
    }

    let total_min = suite_start.elapsed().as_secs_f64() / 60.0;
    eprintln!(
        "\nstress-long SUMMARY | scripts={ran} seeds={}..={} actions={total_actions} clean_moves={total_clean_moves} clean_typing={total_clean_typing} stay_pushes={total_stay_pushes} emergencies={total_emergencies} jump_backs={total_jump_backs} handover_races={total_handover_races} failures={} elapsed={total_min:.2}m",
        single_seed.unwrap_or(start_seed),
        seed.wrapping_sub(1),
        reports.len()
    );
    assert!(
        reports.is_empty(),
        "{} stress script(s) failed:\n{}",
        reports.len(),
        reports.join("\n")
    );
}

/// The two computers of short-suite seed 107: a Mac that owns the Space and translates the PC's
/// shortcuts, and a PC, with a relay between them that can make the control stream stand still.
#[cfg(test)]
fn mac_and_pc_over_a_relay(seed: u64) -> ScriptConfig {
    ScriptConfig {
        seed,
        hosts: 2,
        oses: vec![Os::MacOs, Os::Windows],
        models: vec![
            OsPointerModel::MacOs { warp: MacWarp::JumpInNextEvent, filter: MacFilter::Current },
            OsPointerModel::Windows { stale_sample: true },
        ],
        combine_devices: true,
        modifier_layout: ModifierLayout::None,
        initial_translation: vec![true, false],
        timing: TimingMode::Fast,
        link_mode: LinkMode::FaultRelay,
    }
}

/// What short-suite seed 107 came down to (it failed about one run in three with "no stuck
/// keys": Left Control down on the Mac). The PC holds the Windows key for the Mac, where it is
/// Control. The control stream stands still, the PC is locked and so lets go of the key: that
/// release is in the stream. 0.4 s later the stream is open again.
///
/// The Mac keeps Control down until the release arrives or it gives the link up, which is the
/// product's rule for modifiers and buttons (repeating keys go after the held-key guard). In
/// the test's fast timing that is 0.9 s after the stream stopped. The final check used to look
/// 0.25 s after opening the link and called the key stuck. This script is that case every time;
/// the seed needed a 1 ms race to go one way first.
#[test]
#[cfg_attr(not(windows), ignore = "the relay needs every 127.x.y.z address, which only Windows gives")]
fn a_release_in_a_stream_that_stood_still_is_waited_for_and_not_called_a_stuck_key() {
    const MAC: usize = 0;
    const PC: usize = 1;
    let mut rig = StressRig::start(&mac_and_pc_over_a_relay(9_107)).expect("rig");
    let mac_keys = |rig: &StressRig| -> Vec<(u16, bool)> {
        rig.hosts[MAC]
            .mock
            .injected_since(0)
            .into_iter()
            .filter_map(|(_, ev)| match ev {
                InjectedEvent::Key { usage, down } => Some((usage, down)),
                _ => None,
            })
            .collect()
    };
    let script = [
        Action::KeyEdge { host: PC, usage: LGUI, down: true },
        Action::Wait { ms: 30 },
        Action::LinkFault { a: MAC, b: PC, fault: NetFault::TcpStall },
        Action::HostAvailability { host: PC, change: AvailChange::Lock(true) },
        Action::Wait { ms: 400 },
    ];
    for (idx, action) in script.iter().enumerate() {
        rig.execute(idx, action).expect("action");
        if idx == 0 {
            // "By meaning": the Windows key of a PC keyboard is the Mac's Control.
            assert!(
                wait_until(Duration::from_secs(2), || mac_keys(&rig) == [(LCTRL, true)]),
                "the Mac holds Control for the PC's Windows key: {:02X?}",
                mac_keys(&rig)
            );
        }
    }
    // The PC let go when it was locked, and the Mac has not heard of it: the stream stands still.
    assert!(!rig.hosts[PC].mock.is_grabbed(), "the locked PC keeps its own keyboard");
    assert_eq!(mac_keys(&rig), [(LCTRL, true)], "the release is still in the stream");

    let opened = Instant::now();
    let result = rig.verify_final_invariants();
    let keys = rig.hosts[MAC].mock.injected_since(0);
    let _ = rig.stop();
    result.expect("nothing is left held once what was on its way has arrived");
    let let_go = keys
        .iter()
        .find(|(_, ev)| matches!(ev, InjectedEvent::Key { usage: LCTRL, down: false }))
        .map(|(at, _)| at.saturating_duration_since(opened))
        .expect("the Mac let go of Control");
    eprintln!("the Mac let go of Control {let_go:?} after the stream was opened again");
}

/// Short-suite seed 107 itself, with its race decided the way that failed: the PC has heard of
/// the Mac's emergency release before its hand presses the next key, so the key goes to the Mac.
#[test]
#[cfg_attr(not(windows), ignore = "the relay needs every 127.x.y.z address, which only Windows gives")]
fn stress_seed_107_passes_when_the_pc_hears_the_emergency_release_first() {
    let mut script = generate_script(107, Some(ScriptProfile::FastFault));
    script.actions.truncate(22);
    let release = script
        .actions
        .iter()
        .position(|a| matches!(a, Action::EmergencyRelease { .. }))
        .expect("seed 107 has an emergency release");
    script.actions.insert(release + 1, Action::Wait { ms: 40 });
    let outcome = run_script(&script);
    if let Err(err) = outcome.result {
        panic!("{}", format_failure_report(107, &script, &err, &script, &err, &outcome.trace));
    }
}
