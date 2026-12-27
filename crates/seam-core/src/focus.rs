use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use seam_proto::keymap::{self, hid, remap_modifier};
use seam_proto::{
    Button, FocusState, HostId, Layout, Message, ModifierLayout, MomentumPhase, Motion, Os, Platform,
    ScrollEvent,
};

use crate::layout::{
    check_local_exit_with_edge, resolve_exit_with_deadzone, Edge, Point, Target,
    DEFAULT_CORNER_DEADZONE,
};
use crate::hotkeys::{HotkeyAction, Hotkeys, MASK_KEY};

/// Maximum number of hops an in-flight input message may be relayed between hosts during a
/// focus transition (prevents any possibility of a relay loop).
pub const MAX_RELAY_HOPS: u8 = 2;

/// Minimum local pointer movement distance (in logical units) within [`FOCUS_TAKE_MOTION_WINDOW_MS`]
/// required on a non-focus host to steal focus back when `combine_devices == false`.
pub const FOCUS_TAKE_MOTION_THRESHOLD: f64 = 6.0;

/// Sliding time window (milliseconds) for accumulating local pointer movement toward
/// [`FOCUS_TAKE_MOTION_THRESHOLD`] when `combine_devices == false`. Prevents slow 1-px resting
/// optical-sensor jitter/drift over seconds from accumulating into a spurious `FocusTake`.
pub const FOCUS_TAKE_MOTION_WINDOW_MS: u64 = 200;

/// Cooldown (milliseconds) after receiving a `FocusGrant` across a display edge during which an
/// immediate reverse crossing back off that same entry edge is ignored unless the cursor first
/// moves inward by [`CROSSING_INWARD_CLEAR_PX`]. Prevents edge-seam ping-pong / oscillation.
pub const CROSSING_REVERSE_COOLDOWN_MS: u64 = 150;

/// A single device report this long, straight back towards the border the cursor has just
/// crossed, is not a hand: see [`FocusSession::without_reverse_lunge`].
pub const REVERSE_LUNGE_UNITS: f64 = 120.0;

/// Inward movement distance (logical units away from the entry edge) that immediately clears the
/// post-crossing reverse cooldown so deliberate quick returns remain responsive.
pub const CROSSING_INWARD_CLEAR_PX: f64 = 8.0;

/// For this long after a `FocusGrant`, a report of this host's own device whose motion does not
/// explain its place is doubted: the entry placement is asynchronous on some systems, and until
/// it lands reports can still carry the place where the cursor was parked, far from the entry
/// point. Such a report is known by what follows it: the next one is back at the entry point.
pub const ENTRY_PLACEMENT_SETTLE_MS: u64 = 50;

/// Maximum number of local triggering/follow-up events buffered while waiting (~1 RTT) for
/// `FocusGrant` after sending `FocusTake`.
pub const MAX_PENDING_TAKE_EVENTS: usize = 64;

/// Maximum time (milliseconds) a non-focus host waits for `FocusGrant` after sending `FocusTake`
/// before expiring `take_pending` so a dropped/ignored `FocusTake` (e.g., peer still processing
/// a mode toggle or partial mesh) can never wedge local input.
pub const FOCUS_TAKE_PENDING_TIMEOUT_MS: u64 = 350;

/// How long (milliseconds) after handing the cursor on a host keeps forwarding motion that still
/// arrives for the epoch it gave away. The driver stops sending such motion as soon as it hears of
/// the hand-off, so this only bounds a driver that never does.
pub const HANDOFF_CARRY_WINDOW_MS: u64 = 1000;

/// A hand whose last report is older than this had come to rest. Longer than a link holds
/// things back as a rule, shorter than it takes to change from one computer's mouse to
/// another's and cross a border with it. See [`FocusSession::returns_own_travel`].
const OWN_HAND_STILL_MS: u64 = 500;

/// How long (milliseconds) a motion sample for a focus epoch this host has not reached yet is
/// kept. Motion travels over UDP and the grant that starts its epoch over TCP, so the first
/// samples after a crossing can arrive before the grant.
pub const EARLY_MOTION_WINDOW_MS: u64 = 500;

/// How many of those samples are kept per peer, in order. When more arrive the oldest go: motion
/// is cumulative, so no travel is lost, only the path the cursor took before the samples kept.
pub const EARLY_MOTION_MAX_SAMPLES: usize = 256;

/// "This host understands hand-off echoes" (0.8.6), sent once over TCP when a peer connects.
///
/// It travels as a `Motion` with sequence number zero, which every receiver since 0.2 ignores
/// (`ReceiverTracker::apply_motion` never applies sequence zero), so older computers are not
/// disturbed and simply never send one.
pub fn handoff_echo_beacon() -> Motion {
    Motion { epoch: 0, seq: 0, cum_dx: 1.0, cum_dy: 0.0 }
}

pub fn is_handoff_echo_beacon(motion: &Motion) -> bool {
    motion.epoch == 0 && motion.seq == 0 && motion.cum_dx == 1.0 && motion.cum_dy == 0.0
}

/// Where a jump lands on a computer that says nothing better: the centre of its main display
/// (its first display when none is marked as main).
///
/// The computer that jumps writes this point into the grant, so a 0.8.5 computer lands there.
/// A newer one recognises the point ([`is_jump_entry`]) and uses the place where its cursor
/// last was instead. An edge crossing never enters at the centre of a display, and a grant
/// that answers `FocusTake` at that very point would put the cursor where it already is.
pub fn jump_entry(host: HostId, displays: &[seam_proto::DisplayInfo]) -> Option<Target> {
    let display = displays.iter().find(|d| d.primary).or_else(|| displays.first())?;
    Some(Target {
        host,
        display_id: display.id,
        x: f64::from(display.width / 2),
        y: f64::from(display.height / 2),
    })
}

/// Whether a grant's entry point is the one [`jump_entry`] gives for these displays.
pub fn is_jump_entry(displays: &[seam_proto::DisplayInfo], display_id: u32, x: f64, y: f64) -> bool {
    jump_entry(HostId::nil(), displays)
        .is_some_and(|entry| entry.display_id == display_id && entry.x == x && entry.y == y)
}

/// "This computer really runs `platform`", for a platform that protocol 8 cannot name: a Linux
/// computer says `Os::Windows` in every message, because a third `Os` value cannot be decoded
/// by 0.8.0 to 0.8.5 (`seam-proto/tests/linux_identity.rs`). Sent once over TCP when a peer
/// connects, in the same disguise as [`handoff_echo_beacon`]: a `Motion` with sequence number
/// zero, which every receiver ignores. `cum_dx` 2 says "platform", `cum_dy` says which.
///
/// `None` for the platforms the wire names itself: they send nothing new.
pub fn platform_beacon(platform: Platform) -> Option<Motion> {
    match platform {
        Platform::Linux => Some(Motion { epoch: 0, seq: 0, cum_dx: 2.0, cum_dy: 1.0 }),
        Platform::Windows | Platform::MacOs => None,
    }
}

/// The platform a [`platform_beacon`] announces. It decides what the interface shows and
/// nothing else; an unknown code is not a beacon.
pub fn platform_from_beacon(motion: &Motion) -> Option<Platform> {
    if motion.epoch != 0 || motion.seq != 0 || motion.cum_dx != 2.0 {
        return None;
    }
    (motion.cum_dy == 1.0).then_some(Platform::Linux)
}

/// The part of an injected move `(dx, dy)` that the outer `edge` cut off, given the cursor before
/// (`start`) and after (`end`) the move as `(display_id, x, y)`. The focus host forwards it to the
/// host the cursor crosses onto, so a large step (a burst after a network stall) is not shortened
/// to the distance that was left to the edge.
///
/// Only the axis that hit the edge is returned, never more than the move itself and never against
/// its direction. `(0, 0)` when the move changed display on the way or the positions disagree.
pub fn blocked_remainder(
    start: (u32, f64, f64),
    end: (u32, f64, f64),
    dx: f64,
    dy: f64,
    edge: Edge,
) -> (f64, f64) {
    if start.0 != end.0 {
        return (0.0, 0.0);
    }
    let left_over = |requested: f64, used: f64| {
        let rest = requested - used;
        if rest.is_finite() && rest * requested > 0.0 {
            rest.clamp(-requested.abs(), requested.abs())
        } else {
            0.0
        }
    };
    match edge {
        Edge::Left | Edge::Right => (left_over(dx, end.1 - start.1), 0.0),
        Edge::Top | Edge::Bottom => (0.0, left_over(dy, end.2 - start.2)),
    }
}

/// Measure an injected crossing in one OS coordinate system even when one step
/// went through a second local display. The two display-local x or y values alone
/// say nothing about the distance used. Keep the conservative fallback if a
/// display vanished or the cursor moved against the requested step.
pub fn injected_remainder(
    displays: &[seam_proto::DisplayInfo],
    start: (u32, f64, f64),
    end: (u32, f64, f64),
    dx: f64,
    dy: f64,
    edge: Edge,
) -> (f64, f64) {
    if start.0 == end.0 {
        return blocked_remainder(start, end, dx, dy, edge);
    }
    let display = |id| displays.iter().find(|d| d.id == id);
    let (Some(a), Some(b)) = (display(start.0), display(end.0)) else {
        return (0.0, 0.0);
    };
    let x = start.1 + f64::from(a.local_x) - f64::from(b.local_x);
    let y = start.2 + f64::from(a.local_y) - f64::from(b.local_y);
    let used = match edge {
        Edge::Left | Edge::Right => (end.1 - x) * dx,
        Edge::Top | Edge::Bottom => (end.2 - y) * dy,
    };
    if used <= 0.0 {
        return (0.0, 0.0);
    }
    blocked_remainder((end.0, x, y), end, dx, dy, edge)
}

/// Maximum focus epoch accepted over the network (exclusive ceiling: valid wire epochs are
/// strictly `< MAX_WIRE_EPOCH`, preventing `u64::MAX` LWW lockouts and `+ 1` ceiling bricking).
pub const MAX_WIRE_EPOCH: u64 = u64::MAX / 2;

/// Maximum single-message jump allowed ahead of a host's local Lamport counter (focus epochs,
/// availability fences, layout/options versions, topology profile `last_used`, clipboard seqs).
///
/// 100 million allows a computer offline for months/years in a heavily used Space (e.g. 10,000
/// crossings/day for >25 years) to catch up seamlessly, while making it infeasible for a malicious
/// peer to reach `u64::MAX / 2` (~9.2e10 packets).
pub const MAX_COUNTER_JUMP: u64 = 100_000_000;

/// Returns `true` when an incoming remote Lamport counter is strictly within `(0, ceiling)` and
/// does not jump more than [`MAX_COUNTER_JUMP`] ahead of `local`.
#[inline]
pub const fn wire_counter_valid(incoming: u64, local: u64, ceiling: u64) -> bool {
    incoming > 0 && incoming < ceiling && incoming <= local.saturating_add(MAX_COUNTER_JUMP)
}

/// Advance a local Lamport counter by 1 without ever reaching or exceeding `ceiling`.
#[inline]
pub const fn next_wire_counter(current: u64, ceiling: u64) -> u64 {
    let max_local = ceiling.saturating_sub(1);
    let next = current.saturating_add(1);
    if next > max_local {
        max_local
    } else {
        next
    }
}

/// Maximum simultaneously held or relayed HID keys tracked per remote peer (bounds receiver memory
/// and prevents massive OS key-release storms on disconnect).
pub const MAX_HELD_KEYS_PER_PEER: usize = 128;

/// Return `true` if `incoming` supersedes `current` according to the Space-wide focus LWW rule:
/// higher `epoch` wins; equal `epoch` breaks ties by higher `host` [`HostId`], then by higher
/// `driver`. The order is total: two computers that know the same claims hold the same one, also
/// when two keyboards sent the cursor to the same computer in the same instant. (Up to
/// 0.8.6-beta.1 the driver did not count, and those two kept different drivers for good.)
#[inline]
pub fn focus_precedes(incoming: FocusState, current: FocusState) -> bool {
    (incoming.epoch, incoming.host, incoming.driver) > (current.epoch, current.host, current.driver)
}

/// Deterministic focus conflict resolution: returns whichever state wins under [`focus_precedes`]
/// (if identical, keeps `current`).
#[inline]
pub fn merge_focus(current: FocusState, incoming: FocusState) -> FocusState {
    if focus_precedes(incoming, current) {
        incoming
    } else {
        current
    }
}

/// A synthetic input-release event emitted when leaving a host, disconnecting, or shutting down
/// so no key or mouse button is ever left stuck down.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReleaseEvent {
    MouseButtonUp { button: Button },
    KeyUp { usage: u16 },
}

impl ReleaseEvent {
    /// Convert this release event into a protocol v3 release [`Message`] (with zero motion sync
    /// so releasing a key on an old focus host never moves its cursor).
    pub fn into_message(self, hops: u8) -> Message {
        match self {
            ReleaseEvent::MouseButtonUp { button } => Message::MouseButton {
                epoch: 0,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                button,
                down: false,
                hops,
            },
            ReleaseEvent::KeyUp { usage } => Message::Key {
                epoch: 0,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                usage,
                down: false,
                hops,
            },
        }
    }
}

/// Tracks currently pressed HID keys and mouse buttons in deterministic order and drains release
/// events on disconnect or `ReleaseAll`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldInputs {
    keys: BTreeSet<u16>,
    buttons: BTreeSet<Button>,
}

impl HeldInputs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_key(&mut self, usage: u16, down: bool) {
        if down {
            self.keys.insert(usage);
        } else {
            self.keys.remove(&usage);
        }
    }

    pub fn on_button(&mut self, button: Button, down: bool) {
        if down {
            self.buttons.insert(button);
        } else {
            self.buttons.remove(&button);
        }
    }

    fn holds(&self, what: Pressed) -> bool {
        match what {
            Pressed::Key(usage) => self.keys.contains(&usage),
            Pressed::Button(button) => self.buttons.contains(&button),
        }
    }

    fn set(&mut self, what: Pressed, down: bool) {
        match what {
            Pressed::Key(usage) => self.on_key(usage, down),
            Pressed::Button(button) => self.on_button(button, down),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    pub fn held_keys(&self) -> &BTreeSet<u16> {
        &self.keys
    }

    pub fn held_buttons(&self) -> &BTreeSet<Button> {
        &self.buttons
    }

    /// Release the keys the operating system repeats while they are down: everything but the
    /// modifiers. Buttons and modifiers stay as they are.
    pub fn drain_repeating_keys(&mut self) -> Vec<ReleaseEvent> {
        let repeating: Vec<u16> =
            self.keys.iter().copied().filter(|usage| !seam_proto::keymap::is_modifier(*usage)).collect();
        for usage in &repeating {
            self.keys.remove(usage);
        }
        repeating.into_iter().map(|usage| ReleaseEvent::KeyUp { usage }).collect()
    }

    /// Clear all held state and return deterministic release events (mouse buttons first, then keys).
    pub fn drain_releases(&mut self) -> Vec<ReleaseEvent> {
        let mut releases = Vec::with_capacity(self.buttons.len() + self.keys.len());
        for button in std::mem::take(&mut self.buttons) {
            releases.push(ReleaseEvent::MouseButtonUp { button });
        }
        for usage in std::mem::take(&mut self.keys) {
            releases.push(ReleaseEvent::KeyUp { usage });
        }
        releases
    }
}

/// Check whether `usage` is one of the modifiers participating in `Ctrl+Alt+Shift+Esc`.
fn is_emergency_modifier(usage: u16) -> bool {
    matches!(
        usage,
        hid::KEY_LEFT_CONTROL
            | hid::KEY_RIGHT_CONTROL
            | hid::KEY_LEFT_ALT
            | hid::KEY_RIGHT_ALT
            | hid::KEY_LEFT_SHIFT
            | hid::KEY_RIGHT_SHIFT
    )
}

/// Check whether pressing `usage` triggers the emergency release hotkey `Ctrl+Alt+Shift+Esc`.
fn is_emergency_hotkey(held: &BTreeMap<u16, SeenModifier>, usage: u16, down: bool) -> bool {
    let either = |left, right| held.contains_key(&left) || held.contains_key(&right);
    down
        && usage == hid::KEY_ESCAPE
        && either(hid::KEY_LEFT_CONTROL, hid::KEY_RIGHT_CONTROL)
        && either(hid::KEY_LEFT_ALT, hid::KEY_RIGHT_ALT)
        && either(hid::KEY_LEFT_SHIFT, hid::KEY_RIGHT_SHIFT)
}

/// A local input event queued on a non-focus host (`combine_devices == false`) while waiting for
/// `FocusGrant` so the triggering event is applied locally once focus arrives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PendingLocalEvent {
    MoveRel { dx: f64, dy: f64 },
    Button { button: Button, down: bool },
    Scroll(ScrollEvent),
    Key { usage: u16, down: bool },
}

/// Side effect produced by [`FocusSession`] for the daemon engine to execute.
#[derive(Debug, Clone, PartialEq)]
pub enum FocusAction {
    /// Enable (`true`) or disable (`false`) local pointer/keyboard grab.
    SetGrab(bool),
    /// Warp the local OS cursor to display-local logical coordinates `(x, y)` on `display_id`.
    WarpLocal { display_id: u32, x: f64, y: f64 },
    /// Inject a queued local triggering event after focus was granted back via `FocusTake`.
    ReplayLocal(PendingLocalEvent),
    /// Send a reliable TCP protocol message to peer `to`.
    SendTcp { to: HostId, message: Message },
    /// Broadcast a reliable TCP protocol message to all online peers (optionally skipping `except`).
    BroadcastTcp {
        except: Option<HostId>,
        message: Message,
    },
    /// Send a cumulative relative motion sample to peer `to` (UDP fast path or TCP fallback).
    SendMotion { to: HostId, motion: Motion },
}

/// Tracks a recent `FocusGrant` entry position so immediate jitter right on the entry seam does
/// not ping-pong focus back to the previous host within [`CROSSING_REVERSE_COOLDOWN_MS`] unless
/// the cursor first moves inward by [`CROSSING_INWARD_CLEAR_PX`].
#[derive(Debug, Clone, Copy, PartialEq)]
struct EntryEdgeGuard {
    display_id: u32,
    x: f64,
    y: f64,
    entered_at_ms: u64,
    inward_cleared_x: bool,
    inward_cleared_y: bool,
    /// The last place the guard took as the cursor's: the entry point at first.
    seen_x: f64,
    seen_y: f64,
    /// Early reports whose place their own motion did not explain, as long as each one goes on
    /// from the one before. They count as long as they last, and not at all once a report
    /// jumps back.
    doubted: Option<DoubtedReports>,
    // Observations only. Neither flag used by should_suppress_exit depends on these.
    opened: [Clearance; 2],
}

/// What first cleared the guard on the axis of an accepted edge crossing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Clearance {
    #[default]
    Unknown,
    Hand,
    Echo,
    Injection,
    Provisional,
    Expired,
    OtherDisplay,
    Other,
}

/// Snapshot immediately before the grant discards the old guard.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExitObservation {
    pub edge: Edge,
    pub clearance: Clearance,
    pub doubted: bool,
    /// The deciding report continued the preceding provisional run.
    pub continued: bool,
    pub button: bool,
}

/// See [`EntryEdgeGuard::doubted`]: where the last of them was, and what they would clear.
#[derive(Debug, Clone, Copy, PartialEq)]
struct DoubtedReports {
    continued: bool,
    display_id: u32,
    x: f64,
    y: f64,
    inward_x: bool,
    inward_y: bool,
}

impl EntryEdgeGuard {
    fn new(display_id: u32, x: f64, y: f64, entered_at_ms: u64) -> Self {
        Self {
            display_id,
            x,
            y,
            entered_at_ms,
            inward_cleared_x: false,
            inward_cleared_y: false,
            seen_x: x,
            seen_y: y,
            doubted: None,
            opened: [Clearance::Unknown; 2],
        }
    }

    fn note_clearance(&mut self, source: Clearance) {
        for (origin, cleared) in self.opened.iter_mut().zip([self.inward_cleared_x, self.inward_cleared_y]) {
            if cleared && *origin == Clearance::Unknown {
                *origin = source;
            }
        }
    }

    /// A report of this host's own device, located at `(x, y)` after moving by `(dx, dy)`.
    /// Returns `false` when the guard is over, as [`Self::note_cursor`] does.
    ///
    /// A report whose own motion explains its place counts at once, with room for a system
    /// that speeds the pointer up or joins reports. After [`ENTRY_PLACEMENT_SETTLE_MS`] every
    /// report counts. An early report far from where the cursor can be is doubted, and so is
    /// every report that goes on from it: together they count like any others (a hand that
    /// really is there may return at once), until a report jumps back to where the guard has
    /// the cursor. Then they showed the place from before the entry placement, and never count.
    #[allow(clippy::too_many_arguments)]
    fn note_local_report(&mut self, display_id: u32, x: f64, y: f64, dx: f64, dy: f64, now_ms: u64) -> bool {
        let reaches = |from: (u32, f64, f64), factor: f64, room: f64| {
            from.0 == display_id
                && (x - from.1).abs() <= dx.abs() * factor + room
                && (y - from.2).abs() <= dy.abs() * factor + room
        };
        let settled = now_ms.saturating_sub(self.entered_at_ms) >= ENTRY_PLACEMENT_SETTLE_MS;
        if let Some(mut doubted) = self.doubted.take() {
            if reaches((doubted.display_id, doubted.x, doubted.y), 2.0, 48.0) {
                doubted.continued = true;
                doubted.x = x;
                doubted.y = y;
                doubted.inward_x |= (x - self.x).abs() >= CROSSING_INWARD_CLEAR_PX;
                doubted.inward_y |= (y - self.y).abs() >= CROSSING_INWARD_CLEAR_PX;
                if !settled {
                    self.doubted = Some(doubted);
                    return true;
                }
                // They went on past the time a placement takes: the cursor is there.
                self.inward_cleared_x |= doubted.inward_x;
                self.inward_cleared_y |= doubted.inward_y;
                self.note_clearance(Clearance::Provisional);
                return self.note_cursor(display_id, x, y);
            }
            // Jumped back, or somewhere else: what they showed was not the cursor.
        }
        if settled || reaches((self.display_id, self.seen_x, self.seen_y), 1.5, 24.0) {
            return self.note_cursor(display_id, x, y);
        }
        self.doubted = Some(DoubtedReports {
            continued: false,
            display_id,
            x,
            y,
            inward_x: display_id == self.display_id && (x - self.x).abs() >= CROSSING_INWARD_CLEAR_PX,
            inward_y: display_id == self.display_id && (y - self.y).abs() >= CROSSING_INWARD_CLEAR_PX,
        });
        true
    }

    fn note_cursor(&mut self, display_id: u32, x: f64, y: f64) -> bool {
        if display_id != self.display_id {
            return false;
        }
        self.seen_x = x;
        self.seen_y = y;
        if (x - self.x).abs() >= CROSSING_INWARD_CLEAR_PX {
            self.inward_cleared_x = true;
        }
        if (y - self.y).abs() >= CROSSING_INWARD_CLEAR_PX {
            self.inward_cleared_y = true;
        }
        true
    }

    /// Returns `true` if exiting across `edge` at `(display_id, x, y)` at `now_ms` should be
    /// suppressed as an immediate reverse bounce on the entry seam.
    fn should_suppress_exit(&self, display_id: u32, x: f64, y: f64, edge: Edge, now_ms: u64) -> bool {
        if display_id != self.display_id {
            return false;
        }
        if now_ms.saturating_sub(self.entered_at_ms) >= CROSSING_REVERSE_COOLDOWN_MS {
            return false;
        }
        const SEAM_MATCH_TOLERANCE_PX: f64 = 2.0;
        // Doubted reports that are still going on count: the report at the seam came from them.
        let doubted = self.doubted.filter(|d| d.display_id == self.display_id);
        match edge {
            Edge::Left | Edge::Right => {
                !(self.inward_cleared_x || doubted.is_some_and(|d| d.inward_x))
                    && (x - self.x).abs() <= SEAM_MATCH_TOLERANCE_PX
            }
            Edge::Top | Edge::Bottom => {
                !(self.inward_cleared_y || doubted.is_some_and(|d| d.inward_y))
                    && (y - self.y).abs() <= SEAM_MATCH_TOLERANCE_PX
            }
        }
    }
}

/// A net echo can hide an entire excursion into the display and back. Keep only
/// the last two turns of each axis of the local hand, in stream coordinates.
/// They prove clearance without posting intermediate moves or delaying the echo.
#[derive(Debug, Clone, Copy, Default)]
struct HandTurns {
    previous: f64,
    turns: [(u64, f64); 2],
}

impl HandTurns {
    fn note(&mut self, seq: u64, before: f64, delta: f64) {
        if delta != 0.0 {
            if self.previous * delta < 0.0 {
                self.turns[1] = self.turns[0];
                self.turns[0] = (seq, before);
            }
            self.previous = delta;
        }
    }

    fn cleared(&self, seq: u64, applied: f64, sent: f64, entry: f64, seen: f64) -> bool {
        let inward = if entry <= 2.0 { 1.0 } else { -1.0 };
        // A shorter step back would land *inside* the far guard, losing the
        // next reversal there. Keep the ordinary jitter rule in that case.
        if (seen - entry + sent - applied) * inward > -CROSSING_INWARD_CLEAR_PX {
            return false;
        }
        self.turns.iter().any(|&(turn, position)| {
            turn > seq && (seen - entry + position - applied) * inward >= CROSSING_INWARD_CLEAR_PX
        })
    }
}

/// A grant starts a new stream before the echo arrives. Keep the old turns
/// with the exact stream the echo will acknowledge.
#[derive(Debug, Clone)]
struct LeftStream {
    to: HostId,
    sent: Motion,
    granted_ms: u64,
    turns: [HandTurns; 2],
}

/// Pure, deterministic v0.2 single-cursor focus & forwarding state machine (one per host).
///
/// Invariants:
/// - The Space replicates the cursor host and the host driving it for each focus epoch.
/// - When `focus.host == local_host`, local capture is ungrabbed (passthrough) and this host
///   decides all crossings from its real cursor (both local moves and injected moves).
/// - A healthy remote-focus participant grabs capture. A detached participant keeps its local
///   pointer until a fresh crossing.
/// - Every forwarded key/button press remembers WHICH host received its `down` (and the exact
///   remapped HID usage) so its `up` is always delivered to that same host even if focus moved.
#[derive(Debug, Clone)]
pub struct FocusSession {
    local_host: HostId,
    local_os: Os,
    focus: FocusState,
    last_granted_epoch: u64,
    sleep_epoch_floor: u64,
    /// The highest epoch another computer claimed that this one did not take over (yet). See
    /// [`Self::hear_claim`].
    heard_epoch: u64,
    capture_active: bool,
    independent: bool,
    // Released by Ctrl+Alt+Shift+Esc: no remote message (Focus, FocusGrant, FocusTake/device call)
    // can clear this or re-grab local devices. Only a deliberate local edge crossing, a jump key
    // pressed here or a local click with Combine devices on (making this host the caller) ends it.
    // It protects this computer's own devices and nothing else: the cursor may still be sent
    // here and may leave again.
    emergency_released: bool,
    /// A relay from before this emergency must not put a released key or button back down.
    emergency_epoch: u64,
    /// Tests: behave like 0.8.0 to 0.8.6-beta.1 (see [`Self::set_old_focus_rules`]).
    old_focus_rules: bool,
    // The lock screen is showing. A device call never takes a password off this computer.
    screen_locked: bool,
    grabbed: bool,
    combine_devices: bool,
    modifier_layout: ModifierLayout,
    corner_deadzone: f64,
    last_local_cursor: (u32, f64, f64),
    // Post-crossing reverse-bounce guard on the focus host.
    entry_guard: Option<EntryEdgeGuard>,
    last_exit: Option<ExitObservation>,
    guard_left_display: bool,
    /// This host's own device has just taken the cursor across this edge and has not reported
    /// since: when, how far beyond the edge the crossing move reached, and the focus epoch
    /// the crossing made.
    own_crossing: Option<(Edge, u64, f64, u64)>,
    reverse_lunge_guard: bool,
    // Who granted this host the cursor, for which epoch and when. See `accepts_handoff_motion`.
    granted_by: Option<(HostId, u64, u64)>,
    /// The last two computers this host's own device moved the cursor on, newest first, and
    /// when it last did. See [`FocusSession::returns_own_travel`].
    own_motion: [Option<(HostId, u64)>; 2],
    // Hand-off echo (see `take_echoed_travel`): whether this host takes part, which peers said
    // they do, and the motion stream this host was sending when it was last granted the cursor.
    handoff_echo: bool,
    echo_peers: BTreeSet<HostId>,
    /// With the time of the grant: an echo is taken only for a short while after it.
    left_stream: Option<LeftStream>,
    early_echo: Option<(HostId, Motion)>,
    hand_turns: [HandTurns; 2],
    // Per-epoch cumulative motion state while forwarding.
    motion_seq: u64,
    cum_dx: f64,
    cum_dy: f64,
    // Physical HID usage -> (target host that received down, remapped HID usage sent to target).
    forwarded_keys: BTreeMap<u16, (HostId, u16)>,
    // Mouse button -> target host that received down.
    forwarded_buttons: BTreeMap<Button, HostId>,
    // Keys and buttons passed through or replayed on this host while it held focus.
    local_held: HeldInputs,
    // Physical HID usages / mouse buttons that were already released on an old target when focus
    // moved away, awaiting physical release so OS auto-repeats are not re-delivered on the new
    // target and the physical release is not sent twice or leaked locally.
    released_keys_awaiting_up: BTreeSet<u16>,
    released_buttons_awaiting_up: BTreeSet<Button>,
    // Modifiers observed across local/forward transitions for Ctrl+Alt+Shift+Esc detection.
    observed_modifiers: BTreeMap<u16, SeenModifier>,
    // `combine_devices == false` focus-take state.
    take_pending: bool,
    take_pending_since_ms: Option<u64>,
    take_motion_dx: f64,
    take_motion_dy: f64,
    take_motion_window_start_ms: Option<u64>,
    pending_local_events: Vec<PendingLocalEvent>,
    pending_local_keys: BTreeSet<u16>,
    pending_local_buttons: BTreeSet<Button>,
    // Jump keys and "stay here".
    /// `false` makes this host behave like 0.8.5: no hotkey, no pin, no note understood.
    jump_stay: bool,
    hotkeys: Hotkeys,
    /// The settings page is recording a new combination: nothing fires until this time.
    hotkeys_paused_until: Option<u64>,
    hotkey_mask: bool,
    /// Modifier keys that are down on this computer's keyboard, with the time of the press.
    held_modifiers: BTreeMap<u16, u64>,
    /// The hotkey the last key event completed, until the engine collects it.
    fired_hotkey: Option<HotkeyAction>,
    /// The user pinned the cursor to this computer. Only ever set while it is the focus host.
    stay: bool,
    /// A full-screen app is in front here and the user asked for the pin in that case.
    auto_stay: bool,
    /// The computer the cursor was on before the one it is on now.
    back_host: Option<HostId>,
    /// Peers that announced their pin state, which also says that they understand a request.
    stay_peers: BTreeSet<HostId>,
    /// The peer that last said it keeps the cursor, and whether by itself (full screen).
    peer_stay: Option<(HostId, bool)>,
}

/// A hotkey's modifiers count as held for this long after their press. A key release that
/// this computer never saw (it happened on the lock screen or a system prompt) would otherwise
/// leave a modifier "down" for good, and plain typing would complete a hotkey.
pub const HOTKEY_MODIFIER_FRESH_MS: u64 = 15_000;

/// A modifier of Ctrl+Alt+Shift+Esc that was down at an emergency release counts for the next one
/// for this long after its press. Without an end, three releases this computer never saw would
/// make an emergency of every Esc; forgotten at once, a second Ctrl+Alt+Shift+Esc would do
/// nothing until the hand let go of everything.
const KEPT_MODIFIER_MS: u64 = 15_000;

#[derive(Debug, Clone, Copy)]
struct SeenModifier {
    pressed_ms: u64,
    /// An emergency release has happened since the press.
    used: bool,
}

/// Why a jump was not made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JumpRefusal {
    /// A mouse button of this computer is down: a jump would drop what is being dragged.
    ButtonHeld,
    /// The target is asleep, locked out, disconnected or not accepting input.
    Unavailable,
    /// This computer cannot capture its keyboard and mouse, so it could not follow the cursor.
    NoCapture,
}

/// Whether edge crossings are off on a computer, and who turned them off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stay {
    Off,
    /// The user's pin.
    On,
    /// A full-screen app is in front and the user asked for the pin in that case.
    Auto,
}

/// What a peer says about the pin without a wire message of its own: like
/// [`handoff_echo_beacon`] these travel as a `Motion` with epoch and sequence number zero,
/// which every receiver since 0.2 ignores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StayNote {
    /// The sender's own state. Sent when a peer connects and whenever it changes, so it also
    /// says "this computer understands a request".
    State(Stay),
    /// "Turn your pin on or off": from the computer whose keyboard drives the cursor there.
    Request(bool),
}

const STAY_STATE_CODE: f64 = 4.0;
const STAY_REQUEST_CODE: f64 = 5.0;

impl StayNote {
    pub fn into_motion(self) -> Motion {
        let (cum_dx, cum_dy) = match self {
            Self::State(Stay::Off) => (STAY_STATE_CODE, 0.0),
            Self::State(Stay::On) => (STAY_STATE_CODE, 1.0),
            Self::State(Stay::Auto) => (STAY_STATE_CODE, 2.0),
            Self::Request(on) => (STAY_REQUEST_CODE, if on { 1.0 } else { 0.0 }),
        };
        Motion { epoch: 0, seq: 0, cum_dx, cum_dy }
    }

    pub fn read(motion: &Motion) -> Option<Self> {
        if motion.epoch != 0 || motion.seq != 0 {
            return None;
        }
        let value = motion.cum_dy;
        if motion.cum_dx == STAY_STATE_CODE {
            Some(Self::State(if value == 1.0 {
                Stay::On
            } else if value == 2.0 {
                Stay::Auto
            } else {
                Stay::Off
            }))
        } else if motion.cum_dx == STAY_REQUEST_CODE {
            Some(Self::Request(value == 1.0))
        } else {
            None
        }
    }
}

impl FocusSession {
    /// Create a new session starting locally focused at epoch 0 (ungrabbed).
    pub fn new(local_host: HostId, local_os: Os) -> Self {
        Self {
            local_host,
            local_os,
            focus: FocusState::new(local_host, 0),
            last_granted_epoch: 0,
            sleep_epoch_floor: 0,
            heard_epoch: 0,
            capture_active: true,
            independent: false,
            emergency_released: false,
            emergency_epoch: 0,
            old_focus_rules: false,
            screen_locked: false,
            grabbed: false,
            combine_devices: true,
            modifier_layout: ModifierLayout::Positional,
            corner_deadzone: DEFAULT_CORNER_DEADZONE,
            last_local_cursor: (1, 100.0, 100.0),
            entry_guard: None,
            last_exit: None,
            guard_left_display: false,
            own_crossing: None,
            reverse_lunge_guard: true,
            granted_by: None,
            own_motion: [None; 2],
            handoff_echo: true,
            echo_peers: BTreeSet::new(),
            left_stream: None,
            early_echo: None,
            hand_turns: Default::default(),
            motion_seq: 0,
            cum_dx: 0.0,
            cum_dy: 0.0,
            forwarded_keys: BTreeMap::new(),
            forwarded_buttons: BTreeMap::new(),
            local_held: HeldInputs::new(),
            released_keys_awaiting_up: BTreeSet::new(),
            released_buttons_awaiting_up: BTreeSet::new(),
            observed_modifiers: BTreeMap::new(),
            take_pending: false,
            take_pending_since_ms: None,
            take_motion_dx: 0.0,
            take_motion_dy: 0.0,
            take_motion_window_start_ms: None,
            pending_local_events: Vec::new(),
            pending_local_keys: BTreeSet::new(),
            pending_local_buttons: BTreeSet::new(),
            jump_stay: true,
            hotkeys: Hotkeys::none(),
            hotkeys_paused_until: None,
            hotkey_mask: true,
            held_modifiers: BTreeMap::new(),
            fired_hotkey: None,
            stay: false,
            auto_stay: false,
            back_host: None,
            stay_peers: BTreeSet::new(),
            peer_stay: None,
        }
    }

    /// Every change of the focus goes through here: it is where "the cursor left this
    /// computer" is known, which ends a pin and names the computer to go back to.
    fn set_focus(&mut self, focus: FocusState) {
        if focus.host != self.focus.host {
            if focus.host == self.local_host {
                self.guard_left_display = false;
                self.last_exit = None;
            }
            self.back_host = Some(self.focus.host);
            // The pin holds the cursor against the screen edges only. Whatever else takes the
            // cursor away (a jump, the emergency release, sleep, a lost link, another
            // computer's own devices) also ends the pin, so it can never strand anybody.
            self.stay = false;
            if self.peer_stay.is_some_and(|(peer, _)| peer != focus.host) {
                self.peer_stay = None;
            }
        }
        // The receiver counts this computer's motion by epoch. Within one epoch the count goes on
        // whatever happens here (the devices left and were called back, capture restarted):
        // started again from one, it would be ignored until it passed the old count.
        if (focus.epoch, focus.host) != (self.focus.epoch, self.focus.host) {
            self.motion_seq = 0;
            self.hand_turns = Default::default();
            self.cum_dx = 0.0;
            self.cum_dy = 0.0;
        }
        self.focus = focus;
    }

    fn forget_jump_stay(&mut self) {
        self.stay = false;
        self.back_host = None;
        self.stay_peers.clear();
        self.peer_stay = None;
        self.fired_hotkey = None;
    }

    #[inline]
    pub fn local_host(&self) -> HostId {
        self.local_host
    }

    #[inline]
    pub fn local_os(&self) -> Os {
        self.local_os
    }

    #[inline]
    pub fn focus(&self) -> FocusState {
        self.focus
    }

    /// Returns `true` when this host currently owns the single Space cursor.
    #[inline]
    pub fn is_focus(&self) -> bool {
        self.focus.host == self.local_host
    }

    /// A host waking from sleep or released via the emergency hotkey keeps its own pointer until
    /// a deliberate local action.
    pub fn local_pointer(&self) -> bool {
        self.independent || self.emergency_released || self.is_focus()
    }

    #[inline]
    pub fn is_independent(&self) -> bool {
        self.independent
    }

    #[inline]
    pub fn is_emergency_released(&self) -> bool {
        self.emergency_released
    }

    #[inline]
    pub fn is_screen_locked(&self) -> bool {
        self.screen_locked
    }

    pub fn set_screen_locked(&mut self, locked: bool) {
        self.screen_locked = locked;
    }

    /// With Combine devices on, a click made on this computer with its own pointing device calls
    /// every device in the Space to it. A computer that kept its devices home after wake, unlock
    /// or restart cannot learn about the click otherwise, and its keyboard would keep typing
    /// locally. If this computer is not the agreed focus host yet, the click claims focus first.
    ///
    /// The call reuses `FocusTake`, which peers ignore while Combine devices is on: sent by the
    /// focus host for itself at the current epoch it means "bring your devices here".
    fn call_devices(&mut self) -> Vec<FocusAction> {
        if !self.combine_devices || self.screen_locked {
            return Vec::new();
        }
        let mut actions = Vec::with_capacity(2);
        self.emergency_released = false;
        self.independent = false;
        if !self.is_focus() || self.focus.epoch == 0 {
            self.set_focus(FocusState::new(self.local_host, self.next_epoch()));
            self.last_granted_epoch = self.focus.epoch;
            self.entry_guard = None;
            self.reset_forwarding_ephemeral();
            actions.push(FocusAction::BroadcastTcp {
                except: None,
                message: Message::Focus {
                    driver: self.local_host,
                    host: self.local_host,
                    epoch: self.focus.epoch,
                },
            });
        }
        actions.push(FocusAction::BroadcastTcp {
            except: None,
            message: Message::FocusTake {
                epoch: self.focus.epoch,
                requester: self.local_host,
                display_id: 0,
                x: 0.0,
                y: 0.0,
            },
        });
        actions
    }

    /// Whether a key or button of this computer's own is down for this computer.
    pub fn holds_local(&self, event: PendingLocalEvent) -> bool {
        match event {
            PendingLocalEvent::Key { usage, .. } => self.local_held.held_keys().contains(&usage),
            PendingLocalEvent::Button { button, .. } => self.local_held.held_buttons().contains(&button),
            PendingLocalEvent::MoveRel { .. } | PendingLocalEvent::Scroll(_) => false,
        }
    }

    /// A device call from the focus host ends local independence, except at the lock screen.
    fn on_device_call<F>(&mut self, from: HostId, epoch: u64, requester: HostId, is_peer_online: F) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> bool,
    {
        if from != requester
            || requester != self.focus.host
            || requester == self.local_host
            || epoch == 0
            || epoch != self.focus.epoch
            || !self.independent
            || self.emergency_released
            || self.screen_locked
            || !is_peer_online(requester)
        {
            return Vec::new();
        }
        let mut actions = self.release_held_on_focus_change();
        self.independent = false;
        self.reset_forwarding_ephemeral();
        self.entry_guard = None;
        if self.capture_active && !self.grabbed {
            self.grabbed = true;
            actions.push(FocusAction::SetGrab(true));
        }
        actions
    }

    pub fn detach_input(&mut self) -> Vec<FocusAction> {
        let mut actions = self.release_held_on_focus_change();
        self.reset_forwarding_ephemeral();
        self.observed_modifiers.clear();
        self.held_modifiers.clear();
        self.stay = false;
        self.entry_guard = None;
        self.independent = true;
        self.grabbed = false;
        actions.push(FocusAction::SetGrab(false));
        actions
    }

    /// A resume may arrive with no preceding suspend. Preserve keys already
    /// held locally and make repeated wake notifications idempotent.
    pub fn keep_input_local(&mut self) -> Vec<FocusAction> {
        self.stay = false;
        if self.local_pointer() {
            self.independent = true;
            Vec::new()
        } else {
            self.detach_input()
        }
    }

    /// Key-up events may have happened on another desktop or during sleep.
    pub fn resume_input(&mut self) {
        self.released_keys_awaiting_up.clear();
        self.released_buttons_awaiting_up.clear();
        self.held_modifiers.clear();
    }

    /// Highest epoch locally known (focus epoch or observed sleep fence).
    #[inline]
    pub fn epoch_anchor(&self) -> u64 {
        self.focus.epoch.max(self.sleep_epoch_floor)
    }

    /// Returns `true` if `epoch` is strictly below `MAX_WIRE_EPOCH` and within the allowed jump
    /// ahead of the local epoch anchor.
    #[inline]
    pub fn is_valid_wire_epoch(&self, epoch: u64) -> bool {
        wire_counter_valid(epoch, self.epoch_anchor(), MAX_WIRE_EPOCH)
    }

    /// Remember an invalidated epoch even when this host has just reconnected.
    pub fn observe_sleep_fence(&mut self, epoch: u64) {
        if self.is_valid_wire_epoch(epoch) {
            self.sleep_epoch_floor = self.sleep_epoch_floor.max(epoch);
        }
    }

    /// Another computer claimed this epoch and this one could not take the claim over: it names
    /// a computer that is not connected here, or that has not said here that it is awake. The
    /// next thing the user does on this computer still comes after it, so that it counts
    /// everywhere. A repair that this computer makes by itself does not: it would take a cursor
    /// away that others are using, on the word of the one computer that knows less.
    pub fn hear_claim(&mut self, epoch: u64) {
        if self.is_valid_wire_epoch(epoch) {
            self.heard_epoch = self.heard_epoch.max(epoch);
        }
    }

    /// The epoch for something the user does here.
    fn next_epoch(&self) -> u64 {
        next_wire_counter(self.epoch_anchor().max(self.heard_epoch), MAX_WIRE_EPOCH)
    }

    /// Whether `incoming` supersedes `current`: [`focus_precedes`].
    pub fn supersedes(&self, incoming: FocusState, current: FocusState) -> bool {
        if self.old_focus_rules {
            return (incoming.epoch, incoming.host) > (current.epoch, current.host);
        }
        focus_precedes(incoming, current)
    }

    /// Tests only: the focus rules of 0.8.0 to 0.8.6-beta.1. The driver does not break a tie, and
    /// a computer that used its emergency release refuses the cursor.
    #[doc(hidden)]
    pub fn set_old_focus_rules(&mut self, on: bool) {
        self.old_focus_rules = on;
    }

    fn refuses_cursor(&self) -> bool {
        self.old_focus_rules && self.emergency_released
    }

    pub fn repair_focus(&mut self, owner: HostId) -> Vec<FocusAction> {
        let mut actions = if self.independent || (self.is_focus() && owner == self.local_host) {
            Vec::new()
        } else {
            self.release_held_on_focus_change()
        };
        // A lease timeout or disconnect can be the only evidence of suspend.
        self.independent |= owner == self.local_host;
        self.forget_pending_local();
        self.reset_forwarding_ephemeral();
        self.entry_guard = None;
        let epoch = next_wire_counter(self.epoch_anchor(), MAX_WIRE_EPOCH);
        self.set_focus(FocusState::new(owner, epoch));
        self.last_granted_epoch = self.focus.epoch;
        self.grabbed = !self.local_pointer() && self.capture_active;
        actions.push(FocusAction::SetGrab(self.grabbed));
        actions.push(FocusAction::BroadcastTcp {
            except: None,
            message: Message::Focus { host: owner, driver: owner, epoch: self.focus.epoch },
        });
        actions
    }

    /// Returns the Space-wide focus host ID.
    #[inline]
    pub fn active_host(&self) -> HostId {
        self.focus.host
    }

    #[inline]
    pub fn is_grabbed(&self) -> bool {
        self.grabbed
    }

    #[inline]
    pub fn is_capture_active(&self) -> bool {
        self.capture_active
    }

    /// Update whether the local OS input capture backend is currently running and healthy.
    ///
    /// When capture becomes inactive, releases any forwarded inputs and ungrabs locally so the
    /// user is never trapped. While capture is inactive, this host will never enter grab/forward
    /// mode. When capture recovers (`false -> true`), enters grab/forward mode only if a remote
    /// peer currently holds focus and is online.
    pub fn set_capture_active<F>(&mut self, active: bool, is_peer_online: F) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> bool,
    {
        if self.capture_active == active {
            return Vec::new();
        }
        self.capture_active = active;
        if !active {
            self.stay = false;
            self.held_modifiers.clear();
            let mut actions = self.release_forwarded(true);
            self.local_held = HeldInputs::new();
            self.released_keys_awaiting_up.clear();
            self.released_buttons_awaiting_up.clear();
            self.reset_forwarding_ephemeral();
            if self.grabbed {
                self.grabbed = false;
                actions.push(FocusAction::SetGrab(false));
            }
            return actions;
        }

        if !self.local_pointer() && !self.grabbed && is_peer_online(self.focus.host) {
            self.grabbed = true;
            return vec![FocusAction::SetGrab(true)];
        }
        Vec::new()
    }

    #[inline]
    pub fn combine_devices(&self) -> bool {
        self.combine_devices
    }

    /// Returns `true` when this non-focus host should forward its local devices (mouse, keyboard,
    /// scroll, buttons) to the current focus host instead of requesting `FocusTake`.
    #[inline]
    fn should_forward_while_grabbed(&self) -> bool {
        self.combine_devices || self.focus.driver == self.local_host
    }

    /// In separate-device mode only the host driving the cursor may send input for this epoch.
    #[inline]
    pub fn accepts_remote_input(&self, from: HostId) -> bool {
        self.combine_devices || self.focus.driver == from
    }

    pub fn accepts_press_epoch(&self, epoch: u64) -> bool {
        epoch >= self.emergency_epoch
    }

    /// Remember that `from` sent the grant this host has just accepted.
    pub fn note_grant_sender(&mut self, from: HostId, now_ms: u64) {
        if self.is_focus() && from != self.local_host {
            self.granted_by = Some((from, self.focus.epoch, now_ms));
        }
    }

    /// The host that handed the cursor to this one may send motion for a short while even in
    /// separate-device mode: it is returning travel that was made for the epoch it gave away
    /// (see [`Self::carry_handoff_motion`]), not driving the cursor with its own devices.
    pub fn accepts_handoff_motion(&self, from: HostId, now_ms: u64) -> bool {
        self.is_focus()
            && self.granted_by.is_some_and(|(host, epoch, at_ms)| {
                host == from
                    && epoch == self.focus.epoch
                    && now_ms.saturating_sub(at_ms) <= 2 * HANDOFF_CARRY_WINDOW_MS
            })
    }

    /// Whether motion that arrives from `from` was made by this host's own device: the cursor
    /// has come home from `from`, and the part of the crossing move beyond the edge and what
    /// was still on its way there come back in `from`'s motion stream, right behind the grant.
    /// With this host as `from`: the same for travel that an echo gave back
    /// ([`Self::take_echoed_travel`]).
    ///
    /// Only a hand that was moving can have travel on its way. Without that the travel is a
    /// third computer's, which this one had passed on.
    ///
    /// A peer with the hand-off echo returns travel ahead of the echo and nothing after it. One
    /// without it (0.8.5 and older) does so for [`HANDOFF_CARRY_WINDOW_MS`], and so does any
    /// peer when the hand has just crossed a third computer on its way: what that one still had
    /// comes back through `from`, behind the echo or, when it pushed the cursor over the last
    /// edge itself, without one and with that computer named as the driver.
    pub fn returns_own_travel(&self, from: HostId, now_ms: u64) -> bool {
        let Some((host, epoch, at_ms)) = self.granted_by else {
            return false;
        };
        let lately = |on: &&(HostId, u64)| at_ms.saturating_sub(on.1) <= OWN_HAND_STILL_MS;
        let mut moved_on = self.own_motion.iter().flatten().filter(lately).peekable();
        if epoch != self.focus.epoch || !self.is_focus() || moved_on.peek().is_none() {
            return false;
        }
        if from == self.local_host {
            return true;
        }
        host == from
            && self.focus.driver != from
            && now_ms.saturating_sub(at_ms) <= HANDOFF_CARRY_WINDOW_MS
            && (self.focus.driver != self.local_host
                || self.left_stream.is_some()
                || !self.echo_peers.contains(&from)
                || moved_on.any(|on| on.0 != from))
    }

    fn note_own_motion(&mut self, now_ms: u64) {
        let on = self.focus.host;
        if self.own_motion[0].is_some_and(|(last, _)| last != on) {
            self.own_motion[1] = self.own_motion[0];
        }
        self.own_motion[0] = Some((on, now_ms));
    }

    /// Turn the hand-off echo off: this host then behaves like 0.8.5 towards every peer.
    pub fn set_handoff_echo(&mut self, on: bool) {
        self.handoff_echo = on;
        if !on {
            self.echo_peers.clear();
            self.reset_echo_history();
        }
    }

    fn reset_echo_history(&mut self) {
        self.left_stream = None;
        self.early_echo = None;
        self.hand_turns = Default::default();
    }

    pub fn handoff_echo(&self) -> bool {
        self.handoff_echo
    }

    /// `peer` announced that it understands hand-off echoes ([`handoff_echo_beacon`]).
    pub fn note_echo_peer(&mut self, peer: HostId) {
        if self.handoff_echo && peer != self.local_host {
            self.echo_peers.insert(peer);
        }
    }

    /// The link to `peer` went away: its next connection announces itself again.
    pub fn forget_echo_peer(&mut self, peer: HostId) {
        self.echo_peers.remove(&peer);
    }

    /// Whether a cursor that `mover`'s motion has just pushed home to `mover` is handed over
    /// with an echo instead of carrying `mover`'s late motion back to it.
    pub fn echoes_handoff_to(&self, mover: HostId) -> bool {
        self.handoff_echo && self.echo_peers.contains(&mover)
    }

    /// An echo that reached this host before the grant it belongs to (the two can travel
    /// apart, as motion and grants do). Only the focus host of the current epoch can be the
    /// sender, and it never sends motion of its own for that epoch. Returns whether it was
    /// kept; collect it with [`Self::take_early_echo`] once the grant has been applied.
    pub fn hold_early_echo(&mut self, from: HostId, echo: Motion) -> bool {
        let early = self.handoff_echo
            && !self.is_focus()
            && from == self.focus.host
            && echo.epoch == self.focus.epoch
            && echo.seq > 0;
        if early {
            self.early_echo = Some((from, echo));
        }
        early
    }

    pub fn take_early_echo(&mut self) -> Option<(HostId, Motion)> {
        self.early_echo.take()
    }

    /// The host that has just granted this one the cursor says how much of this host's motion
    /// stream for the old epoch it applied (`echo`: the stream's epoch, the last sequence number
    /// and the cumulative motion applied). Everything this host sent beyond that was still on
    /// its way when the cursor left, and the other host will not send it back: it is returned
    /// here, once, for this host to apply to the cursor itself.
    ///
    /// Without the echo that travel went to the other computer and back before it moved the
    /// cursor, so the cursor came home a round trip behind the hand that drives it.
    ///
    /// An echo is taken only within the time in which the granting host may return travel at
    /// all ([`Self::accepts_handoff_motion`]). The amount it names is the peer's word, so a
    /// later one would let that peer move this host's cursor once, by any amount, long after
    /// it gave the cursor away (SEAM-09-06).
    pub fn take_echoed_travel(
        &mut self,
        from: HostId,
        echo: Motion,
        now_ms: u64,
    ) -> Option<(f64, f64)> {
        let stream = self.left_stream.as_ref()?;
        if now_ms.saturating_sub(stream.granted_ms) > 2 * HANDOFF_CARRY_WINDOW_MS {
            self.left_stream = None;
            return None;
        }
        if !self.handoff_echo
            || stream.to != from
            || stream.sent.epoch != echo.epoch
            || echo.seq > stream.sent.seq
            || !echo.cum_dx.is_finite()
            || !echo.cum_dy.is_finite()
        {
            return None;
        }
        let LeftStream { sent, turns: [x, y], .. } = self.left_stream.take()?;
        if let Some(guard) = &mut self.entry_guard {
            if self.focus.driver == self.local_host {
                guard.inward_cleared_x |= x.cleared(echo.seq, echo.cum_dx, sent.cum_dx, guard.x, guard.seen_x);
                guard.inward_cleared_y |= y.cleared(echo.seq, echo.cum_dy, sent.cum_dy, guard.y, guard.seen_y);
                guard.note_clearance(Clearance::Echo);
            }
        }
        let (dx, dy) = (sent.cum_dx - echo.cum_dx, sent.cum_dy - echo.cum_dy);
        (dx != 0.0 || dy != 0.0).then_some((dx, dy))
    }

    #[inline]
    pub fn modifier_layout(&self) -> ModifierLayout {
        self.modifier_layout
    }

    #[inline]
    pub fn corner_deadzone(&self) -> f64 {
        self.corner_deadzone
    }

    #[inline]
    pub fn last_local_cursor(&self) -> (u32, f64, f64) {
        self.last_local_cursor
    }

    /// The display watcher can still see the old OS position while the
    /// injection worker is applying this grant.
    pub fn at_granted_entry(&self) -> bool {
        self.entry_guard
            .is_some_and(|g| self.last_local_cursor == (g.display_id, g.x, g.y))
    }

    /// Whether the current run of local reports still awaits placement confirmation.
    pub fn entry_report_doubted(&self) -> bool {
        self.entry_guard.is_some_and(|guard| guard.doubted.is_some())
    }

    /// Whether an early physical report can contribute guard evidence.
    pub fn entry_guard_armed(&self) -> bool {
        self.entry_guard.is_some()
    }

    pub fn set_last_local_cursor(&mut self, display_id: u32, x: f64, y: f64) {
        self.note_position(display_id, x, y, Clearance::Other);
    }

    /// Same position update, with the origin retained only for diagnostics.
    pub fn set_injected_cursor(&mut self, from: HostId, display_id: u32, x: f64, y: f64) {
        let origin = if from == self.local_host { Clearance::Echo } else { Clearance::Injection };
        self.note_position(display_id, x, y, origin);
    }

    fn note_position(&mut self, display_id: u32, x: f64, y: f64, source: Clearance) {
        if x.is_finite() && y.is_finite() {
            self.last_local_cursor = (display_id, x, y);
            if let Some(ref mut guard) = self.entry_guard {
                // A place the caller knows: nothing about it is in doubt.
                guard.doubted = None;
                if !guard.note_cursor(display_id, x, y) {
                    self.guard_left_display = true;
                    self.entry_guard = None;
                } else {
                    guard.note_clearance(source);
                }
            }
        }
    }

    pub fn last_exit(&self) -> Option<ExitObservation> {
        self.last_exit
    }

    fn observe_exit(&mut self, edge: Edge, now_ms: u64, at_edge: Option<EntryEdgeGuard>) {
        let axis = usize::from(matches!(edge, Edge::Top | Edge::Bottom));
        let clearance = match at_edge {
            _ if self.guard_left_display => Clearance::OtherDisplay,
            None => Clearance::Unknown,
            Some(g) if g.display_id != self.last_local_cursor.0 => Clearance::OtherDisplay,
            Some(g) if g.opened[axis] != Clearance::Unknown => g.opened[axis],
            Some(g) if now_ms.saturating_sub(g.entered_at_ms) >= CROSSING_REVERSE_COOLDOWN_MS => Clearance::Expired,
            Some(g) if g.doubted.is_some_and(|d| [d.inward_x, d.inward_y][axis]) => Clearance::Provisional,
            Some(_) => Clearance::Other,
        };
        self.last_exit = Some(ExitObservation {
            edge,
            clearance,
            doubted: at_edge.is_some_and(|g| g.doubted.is_some()),
            continued: at_edge.is_some_and(|g| g.doubted.is_some_and(|d| d.continued)),
            // As for a jump, a button whose up is still owed counts even if a
            // previous crossing already sent a release to the other computer.
            button: !self.local_held.held_buttons().is_empty()
                || !self.forwarded_buttons.is_empty()
                || !self.pending_local_buttons.is_empty()
                || !self.released_buttons_awaiting_up.is_empty(),
        });
    }

    pub fn set_options(
        &mut self,
        combine_devices: bool,
        modifier_layout: ModifierLayout,
        corner_deadzone: f64,
    ) {
        if self.combine_devices != combine_devices {
            self.take_motion_dx = 0.0;
            self.take_motion_dy = 0.0;
            self.take_motion_window_start_ms = None;
            if combine_devices {
                self.take_pending = false;
                self.take_pending_since_ms = None;
                self.pending_local_events.clear();
                self.released_keys_awaiting_up.append(&mut self.pending_local_keys);
                self.released_buttons_awaiting_up.append(&mut self.pending_local_buttons);
            }
        }
        self.combine_devices = combine_devices;
        self.modifier_layout = modifier_layout;
        self.corner_deadzone = corner_deadzone.max(0.0);
    }

    /// Initialize Space focus as the Space creator: starts as focus at epoch 1 so newly joining
    /// peers (epoch 0) yield immediately upon connecting.
    pub fn enter_space_as_creator(&mut self) -> Vec<FocusAction> {
        self.reset_echo_history();
        self.emergency_epoch = 0;
        self.sleep_epoch_floor = 0;
        self.heard_epoch = 0;
        self.forget_jump_stay();
        self.independent = false;
        self.emergency_released = false;
        let mut actions = self.release_forwarded(true);
        self.released_keys_awaiting_up.clear();
        self.released_buttons_awaiting_up.clear();
        self.reset_forwarding_ephemeral();
        self.entry_guard = None;
        self.set_focus(FocusState::new(self.local_host, 1));
        self.last_granted_epoch = 1;
        if self.grabbed {
            self.grabbed = false;
            actions.push(FocusAction::SetGrab(false));
        }
        actions
    }

    /// Initialize Space focus as a joining host: starts ungrabbed at epoch 0 and enters forward
    /// mode only after receiving the Space's current `Focus`.
    pub fn enter_space_as_joiner(&mut self) -> Vec<FocusAction> {
        self.reset_echo_history();
        self.emergency_epoch = 0;
        self.sleep_epoch_floor = 0;
        self.heard_epoch = 0;
        self.forget_jump_stay();
        self.independent = false;
        self.emergency_released = false;
        let mut actions = self.release_forwarded(true);
        self.released_keys_awaiting_up.clear();
        self.released_buttons_awaiting_up.clear();
        self.reset_forwarding_ephemeral();
        self.entry_guard = None;
        self.set_focus(FocusState::new(self.local_host, 0));
        self.last_granted_epoch = 0;
        if self.grabbed {
            self.grabbed = false;
            actions.push(FocusAction::SetGrab(false));
        }
        actions
    }

    /// Reset to standalone local mode when leaving a Space or shutting down.
    pub fn leave_space(&mut self) -> Vec<FocusAction> {
        self.reset_echo_history();
        self.emergency_epoch = 0;
        self.sleep_epoch_floor = 0;
        self.heard_epoch = 0;
        self.forget_jump_stay();
        self.independent = false;
        self.emergency_released = false;
        let mut actions = self.release_forwarded(true);
        actions.extend(self.release_held_on_focus_change());
        self.observed_modifiers.clear();
        self.released_keys_awaiting_up.clear();
        self.released_buttons_awaiting_up.clear();
        self.reset_forwarding_ephemeral();
        self.entry_guard = None;
        self.set_focus(FocusState::new(self.local_host, 0));
        self.last_granted_epoch = 0;
        if self.grabbed {
            self.grabbed = false;
            actions.push(FocusAction::SetGrab(false));
        }
        actions
    }

    /// Handle a local captured pointer motion event (using `now_ms = 0`).
    ///
    /// Returns `(suppress, actions)`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_local_move<F>(
        &mut self,
        layout: &Layout,
        local_display_id: Option<u32>,
        local_x: f64,
        local_y: f64,
        dx: f64,
        dy: f64,
        is_peer_online: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> bool,
    {
        self.on_local_move_at(
            layout,
            local_display_id,
            local_x,
            local_y,
            dx,
            dy,
            0,
            is_peer_online,
        )
    }

    /// Handle a local captured pointer motion event at monotonic timestamp `now_ms`.
    ///
    /// Returns `(suppress, actions)`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_local_move_at<F>(
        &mut self,
        layout: &Layout,
        local_display_id: Option<u32>,
        local_x: f64,
        local_y: f64,
        dx: f64,
        dy: f64,
        now_ms: u64,
        is_peer_online: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> bool,
    {
        if !self.capture_active {
            return (false, Vec::new());
        }
        let dx = if dx.is_finite() { dx } else { 0.0 };
        let dy = if dy.is_finite() { dy } else { 0.0 };

        if self.local_pointer() {
            let Some(display_id) = local_display_id else {
                return (false, Vec::new());
            };
            let previous = self.last_local_cursor;
            if local_x.is_finite() && local_y.is_finite() {
                // Where the report says the cursor is, it is. What the guard makes of it is
                // the guard's own matter.
                self.last_local_cursor = (display_id, local_x, local_y);
                if let Some(ref mut guard) = self.entry_guard {
                    if !guard.note_local_report(display_id, local_x, local_y, dx, dy, now_ms) {
                        self.guard_left_display = true;
                        self.entry_guard = None;
                    } else {
                        guard.note_clearance(Clearance::Hand);
                    }
                }
            }
            let Some((edge, target)) = check_local_exit_with_edge(
                layout,
                self.local_host,
                display_id,
                Point::new(local_x, local_y),
                dx,
                dy,
                self.corner_deadzone,
            ) else {
                return (false, Vec::new());
            };
            if target.host == self.local_host || !is_peer_online(target.host) {
                return (false, Vec::new());
            }
            if self.stay() != Stay::Off {
                // Pinned: the edge is a wall, as on a computer that is in no Space.
                return (false, Vec::new());
            }
            let at_edge = self.entry_guard;
            if let Some(guard) = self.entry_guard {
                if guard.should_suppress_exit(display_id, local_x, local_y, edge, now_ms) {
                    return (false, Vec::new());
                }
                if now_ms.saturating_sub(guard.entered_at_ms) >= CROSSING_REVERSE_COOLDOWN_MS {
                    self.entry_guard = None;
                }
            }
            if (self.independent || self.emergency_released) && previous.0 == display_id {
                // Already resting on the seam after wake or emergency release. One jitter sample is
                // not a fresh crossing; accept an outward push without waiting.
                let (normal, previous_normal, outward) = match edge {
                    Edge::Left | Edge::Right => (local_x, previous.1, dx.abs()),
                    Edge::Top | Edge::Bottom => (local_y, previous.2, dy.abs()),
                };
                if (normal - previous_normal).abs() <= 1.0
                    && self.accumulate_motion(outward, 0.0, now_ms) <= FOCUS_TAKE_MOTION_THRESHOLD.powi(2)
                {
                    return (false, Vec::new());
                }
            }
            self.independent = false;
            self.emergency_released = false;
            self.observe_exit(edge, now_ms, at_edge);
            let mut actions = self.grant_focus_to(target, self.local_host);
            // The border stopped the cursor part of the way through this move. The rest belongs
            // to the other side: without it every crossing costs the hand up to one whole event.
            let (rest_dx, rest_dy) =
                blocked_remainder(previous, (display_id, local_x, local_y), dx, dy, edge);
            self.own_crossing = Some((
                edge,
                now_ms,
                match edge {
                    Edge::Left | Edge::Right => rest_dx.abs(),
                    Edge::Top | Edge::Bottom => rest_dy.abs(),
                },
                self.focus.epoch,
            ));
            actions.extend(self.carry_handoff_motion(self.local_host, rest_dx, rest_dy));
            self.note_own_motion(now_ms);
            return (true, actions);
        }

        // Non-focus host (grabbed).
        if self.should_forward_while_grabbed() {
            let (dx, dy) = self.without_reverse_lunge(dx, dy, now_ms);
            if dx == 0.0 && dy == 0.0 {
                return (true, Vec::new());
            }
            self.note_own_motion(now_ms);
            if self.handoff_echo {
                self.hand_turns[0].note(self.motion_seq, self.cum_dx, dx);
                self.hand_turns[1].note(self.motion_seq, self.cum_dy, dy);
            }
            self.motion_seq += 1;
            self.cum_dx += dx;
            self.cum_dy += dy;
            let motion = Motion {
                epoch: self.focus.epoch,
                seq: self.motion_seq,
                cum_dx: self.cum_dx,
                cum_dy: self.cum_dy,
            };
            return (
                true,
                vec![FocusAction::SendMotion {
                    to: self.focus.host,
                    motion,
                }],
            );
        }

        // `combine_devices == false`: keep cursor hidden until deliberate local motion exceeds
        // `FOCUS_TAKE_MOTION_THRESHOLD` within `FOCUS_TAKE_MOTION_WINDOW_MS`, then request
        // `FocusTake` and replay the accumulated motion locally once granted.
        if dx == 0.0 && dy == 0.0 {
            return (true, Vec::new());
        }
        self.expire_stale_take_pending(now_ms);
        if self.take_pending {
            self.push_pending_local(PendingLocalEvent::MoveRel { dx, dy });
            return (true, Vec::new());
        }

        let dist2 = self.accumulate_motion(dx, dy, now_ms);
        if dist2 > FOCUS_TAKE_MOTION_THRESHOLD * FOCUS_TAKE_MOTION_THRESHOLD {
            let adx = self.take_motion_dx;
            let ady = self.take_motion_dy;
            self.take_motion_dx = 0.0;
            self.take_motion_dy = 0.0;
            self.take_motion_window_start_ms = None;
            let actions = self.trigger_focus_take(
                PendingLocalEvent::MoveRel { dx: adx, dy: ady },
                now_ms,
                is_peer_online,
            );
            return (true, actions);
        }

        (true, Vec::new())
    }

    /// The last defence against a device report that is not hand motion right after this host's
    /// own device took the cursor across a border, such as the displacement of the cursor park
    /// that a platform backend failed to remove. Forwarded as it is, one such report walks the
    /// cursor back out of the screen it has just entered and focus bounces home.
    ///
    /// Only the first report after the crossing is looked at, and only within
    /// [`CROSSING_REVERSE_COOLDOWN_MS`]: if it goes back towards the border by
    /// [`REVERSE_LUNGE_UNITS`] or more and further than the crossing move reached beyond it, it
    /// loses that part. A hand cannot do this: it would have to turn round at full speed
    /// between two reports. The motion along the border is kept. Nothing is cut once the
    /// focus has changed again since the crossing.
    fn without_reverse_lunge(&mut self, dx: f64, dy: f64, now_ms: u64) -> (f64, f64) {
        if dx == 0.0 && dy == 0.0 {
            return (dx, dy);
        }
        let Some((edge, at_ms, inward, epoch)) = self.own_crossing.take() else {
            return (dx, dy);
        };
        if !self.reverse_lunge_guard
            || epoch != self.focus.epoch
            || now_ms.saturating_sub(at_ms) > CROSSING_REVERSE_COOLDOWN_MS
        {
            return (dx, dy);
        }
        let step = match edge {
            Edge::Right => dx,
            Edge::Left => -dx,
            Edge::Bottom => dy,
            Edge::Top => -dy,
        };
        if -step >= REVERSE_LUNGE_UNITS && -step > inward {
            return match edge {
                Edge::Left | Edge::Right => (0.0, dy),
                Edge::Top | Edge::Bottom => (dx, 0.0),
            };
        }
        (dx, dy)
    }

    /// Tests only: forward everything, as 0.8.3 did.
    #[doc(hidden)]
    pub fn set_reverse_lunge_guard(&mut self, on: bool) {
        self.reverse_lunge_guard = on;
    }

    /// Forward travel made by `from`'s devices that the hand-off cut off to the new focus host, in
    /// this host's own cumulative motion stream: what reached this host for the epoch it has just
    /// handed on (see [`ReceiverTracker::carry_handoff_motion`]) and the part of the crossing
    /// move beyond the edge. Sent over TCP so that it arrives after the grant and is not lost.
    ///
    /// Obeys the same rule as this host's own devices: nothing is sent unless they may act there.
    /// Two exceptions keep travel whole in separate-device mode too: travel is always returned
    /// to the computer that made it (a cursor going home to its driver), and travel made by the
    /// driver of the cursor follows the cursor on to the next computer. In both cases the
    /// device that moved is the one that is allowed to; this host only passes it on, and the
    /// new focus host accepts it from the host that granted it the cursor
    /// ([`Self::accepts_handoff_motion`]).
    pub fn carry_handoff_motion(&mut self, from: HostId, dx: f64, dy: f64) -> Vec<FocusAction> {
        if self.is_focus()
            || !(self.should_forward_while_grabbed()
                || from == self.focus.host
                || from == self.focus.driver)
            || !dx.is_finite()
            || !dy.is_finite()
            || (dx == 0.0 && dy == 0.0)
        {
            return Vec::new();
        }
        self.motion_seq += 1;
        self.cum_dx += dx;
        self.cum_dy += dy;
        vec![FocusAction::SendTcp {
            to: self.focus.host,
            message: Message::Motion(Motion {
                epoch: self.focus.epoch,
                seq: self.motion_seq,
                cum_dx: self.cum_dx,
                cum_dy: self.cum_dy,
            }),
        }]
    }

    fn accumulate_motion(&mut self, dx: f64, dy: f64, now_ms: u64) -> f64 {
        match self.take_motion_window_start_ms {
            Some(start) if now_ms.saturating_sub(start) > FOCUS_TAKE_MOTION_WINDOW_MS => {
                self.take_motion_dx = 0.0;
                self.take_motion_dy = 0.0;
                self.take_motion_window_start_ms = Some(now_ms);
            }
            None => {
                self.take_motion_window_start_ms = Some(now_ms);
            }
            Some(_) => {}
        }

        self.take_motion_dx += dx;
        self.take_motion_dy += dy;
        self.take_motion_dx * self.take_motion_dx + self.take_motion_dy * self.take_motion_dy
    }

    /// Handle a local captured mouse button event (using `now_ms = 0`).
    ///
    /// Returns `(suppress, actions)`.
    pub fn on_local_button<F>(
        &mut self,
        button: Button,
        down: bool,
        is_peer_online: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> bool,
    {
        self.on_local_button_at(button, down, 0, is_peer_online)
    }

    /// Handle a local captured mouse button event at monotonic timestamp `now_ms`.
    ///
    /// Returns `(suppress, actions)`.
    pub fn on_local_button_at<F>(
        &mut self,
        button: Button,
        down: bool,
        now_ms: u64,
        is_peer_online: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> bool,
    {
        if !self.capture_active {
            return (false, Vec::new());
        }
        // Always deliver a release for a previously forwarded button to the exact host that
        // received its press, even if focus has since moved (including back to this host!).
        if !down {
            if let Some(target_host) = self.forwarded_buttons.remove(&button) {
                let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target_host);
                return (
                    true,
                    vec![FocusAction::SendTcp {
                        to: target_host,
                        message: Message::MouseButton {
                            epoch,
                            motion_seq,
                            cum_dx,
                            cum_dy,
                            button,
                            down: false,
                            hops: 0,
                        },
                    }],
                );
            }
            if self.released_buttons_awaiting_up.remove(&button) {
                return (true, Vec::new());
            }
            if !self.local_pointer() {
                self.expire_stale_take_pending(now_ms);
            }
            if !self.local_pointer()
                && self.take_pending
                && self.pending_local_buttons.remove(&button)
            {
                self.push_pending_local(PendingLocalEvent::Button {
                    button,
                    down: false,
                });
                return (true, Vec::new());
            }
            self.local_held.on_button(button, false);
            // Button was pressed locally before grab (or we are focus): let local OS handle up.
            return (false, Vec::new());
        }

        self.released_buttons_awaiting_up.remove(&button);

        if self.local_pointer() {
            self.local_held.on_button(button, true);
            return (false, self.call_devices());
        }

        if self.should_forward_while_grabbed() {
            let target = self.focus.host;
            self.forwarded_buttons.insert(button, target);
            let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target);
            return (
                true,
                vec![FocusAction::SendTcp {
                    to: target,
                    message: Message::MouseButton {
                        epoch,
                        motion_seq,
                        cum_dx,
                        cum_dy,
                        button,
                        down: true,
                        hops: 0,
                    },
                }],
            );
        }

        // `combine_devices == false`: click takes focus back and replays click locally.
        self.expire_stale_take_pending(now_ms);
        self.pending_local_buttons.insert(button);
        let actions = self.trigger_focus_take(
            PendingLocalEvent::Button { button, down: true },
            now_ms,
            is_peer_online,
        );
        (true, actions)
    }

    /// Handle a local captured scroll event (using `now_ms = 0`).
    ///
    /// Returns `(suppress, actions)`.
    pub fn on_local_scroll<F>(
        &mut self,
        ev: ScrollEvent,
        is_peer_online: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> bool,
    {
        self.on_local_scroll_at(ev, 0, is_peer_online)
    }

    /// Handle a local captured scroll event at monotonic timestamp `now_ms`.
    ///
    /// Returns `(suppress, actions)`.
    pub fn on_local_scroll_at<F>(
        &mut self,
        ev: ScrollEvent,
        now_ms: u64,
        is_peer_online: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> bool,
    {
        if !self.capture_active || self.local_pointer() {
            return (false, Vec::new());
        }

        if self.should_forward_while_grabbed() {
            let target = self.focus.host;
            let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target);
            return (
                true,
                vec![FocusAction::SendTcp {
                    to: target,
                    message: Message::Scroll {
                        epoch,
                        motion_seq,
                        cum_dx,
                        cum_dy,
                        ev,
                        hops: 0,
                    },
                }],
            );
        }

        self.expire_stale_take_pending(now_ms);
        // `combine_devices == false`: ignore zero-delta phase markers (`MayBegin`/`Ended`/`Cancelled`)
        // and residual trackpad momentum so resting fingers or coasting momentum cannot steal focus.
        if !self.take_pending
            && ((ev.dx == 0.0 && ev.dy == 0.0) || ev.momentum != MomentumPhase::None)
        {
            return (true, Vec::new());
        }

        let actions = self.trigger_focus_take(PendingLocalEvent::Scroll(ev), now_ms, is_peer_online);
        (true, actions)
    }

    /// Handle a local captured keyboard event (`usage` is USB HID Usage Page `0x07`, `now_ms = 0`).
    ///
    /// `peer_os` returns `Some(os)` for currently online peers and `None` for offline peers.
    /// Returns `(suppress, actions)`.
    pub fn on_local_key<F>(
        &mut self,
        usage: u16,
        down: bool,
        peer_os: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> Option<Os>,
    {
        self.on_local_key_at(usage, down, 0, peer_os)
    }

    /// Handle a local captured keyboard event at monotonic timestamp `now_ms`.
    ///
    /// `peer_os` returns `Some(os)` for currently online peers and `None` for offline peers.
    /// Returns `(suppress, actions)`.
    pub fn on_local_key_at<F>(
        &mut self,
        usage: u16,
        down: bool,
        now_ms: u64,
        peer_os: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> Option<Os>,
    {
        if !self.capture_active {
            return (false, Vec::new());
        }
        if is_emergency_modifier(usage) {
            if down {
                self.observed_modifiers.insert(usage, SeenModifier { pressed_ms: now_ms, used: false });
            } else {
                self.observed_modifiers.remove(&usage);
            }
        }
        if keymap::is_modifier(usage) {
            if down {
                self.held_modifiers.insert(usage, now_ms);
            } else {
                self.held_modifiers.remove(&usage);
            }
        }

        // Engine-level emergency hotkey detection (`Ctrl+Alt+Shift+Esc`): works in every state,
        // repeatedly, unconditionally releasing local devices and blocking remote re-grab.
        if usage == hid::KEY_ESCAPE {
            self.observed_modifiers
                .retain(|_, seen| !seen.used || now_ms.saturating_sub(seen.pressed_ms) <= KEPT_MODIFIER_MS);
        }
        if is_emergency_hotkey(&self.observed_modifiers, usage, down) {
            // The same Esc, still held after it did its work. There is nothing left to release,
            // and saying so to the Space with every repeat would take the cursor from everybody.
            let repeat = self.released_keys_awaiting_up.contains(&usage)
                && self.observed_modifiers.values().all(|seen| seen.used)
                && self.emergency_released
                && self.local_pointer()
                && !self.grabbed;
            return (true, if repeat { Vec::new() } else { self.on_emergency_release() });
        }

        self.expire_stale_take_pending(now_ms);

        // Always deliver a key release for a previously forwarded key to the exact host that
        // received its press, using the exact remapped usage that was sent on key-down, even
        // if focus moved (including back to this host) or `modifier_layout` changed!
        if !down {
            if let Some((target_host, mapped_usage)) = self.forwarded_keys.remove(&usage) {
                let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target_host);
                return (
                    true,
                    vec![FocusAction::SendTcp {
                        to: target_host,
                        message: Message::Key {
                            epoch,
                            motion_seq,
                            cum_dx,
                            cum_dy,
                            usage: mapped_usage,
                            down: false,
                            hops: 0,
                        },
                    }],
                );
            }
            if self.released_keys_awaiting_up.remove(&usage) {
                return (true, Vec::new());
            }
            if !self.local_pointer() && self.pending_local_keys.remove(&usage) {
                if self.take_pending {
                    self.push_pending_local(PendingLocalEvent::Key { usage, down: false });
                }
                return (true, Vec::new());
            }
            self.local_held.on_key(usage, false);
            // Key was pressed locally before grab (or we are focus): let local OS handle key-up.
            return (false, Vec::new());
        }

        // Suppress OS key-repeat for a physical key that was already released on the previous
        // focus host when focus moved away, so it is never delivered twice or onto the new host.
        if self.released_keys_awaiting_up.contains(&usage) {
            return (true, Vec::new());
        }

        // One of Seam's own hotkeys. Its key is swallowed here, on the computer whose
        // keyboard was pressed, together with its repeats and its release, so it is typed
        // nowhere. The engine collects the action with `take_fired_hotkey`.
        if let Some(action) = self.hotkey_pressed(usage, now_ms) {
            self.released_keys_awaiting_up.insert(usage);
            self.fired_hotkey = Some(action);
            return (true, self.mask_hotkey(&peer_os));
        }

        if self.local_pointer() {
            self.local_held.on_key(usage, true);
            return (false, Vec::new());
        }

        if self.should_forward_while_grabbed() || self.forwarded_keys.contains_key(&usage) {
            return self.forward_key_down(usage, peer_os);
        }

        // A real non-modifier press on a non-driving host takes focus and replays after grant.
        // Bare modifier `FlagsChanged` / CapsLock events alone must not steal focus (avoids
        //    spurious macOS FlagsChanged / modifier sync steals); emergency hotkey was already
        //    checked above.
        if !self.take_pending && keymap::is_modifier(usage) {
            self.pending_local_keys.insert(usage);
            return (true, Vec::new());
        }
        if !self.take_pending && usage == hid::KEY_CAPS_LOCK {
            return (true, Vec::new());
        }
        if self.take_pending && self.pending_local_keys.contains(&usage) {
            self.push_pending_local(PendingLocalEvent::Key { usage, down: true });
            return (true, Vec::new());
        }
        self.pending_local_keys.insert(usage);
        let actions = self.trigger_focus_take(
            PendingLocalEvent::Key { usage, down: true },
            now_ms,
            |h| peer_os(h).is_some(),
        );
        (true, actions)
    }

    /// Handle a foreign software-injected pointer motion captured while grabbed (e.g., touchpad
    /// driver, Logitech Options+, pen/tablet).
    ///
    /// Forwards while this host is driving or devices are combined. Never triggers `FocusTake`.
    pub fn on_local_synthetic_move(&mut self, dx: f64, dy: f64) -> (bool, Vec<FocusAction>) {
        if !self.capture_active || self.local_pointer() {
            return (false, Vec::new());
        }
        if !self.should_forward_while_grabbed() {
            return (true, Vec::new());
        }
        let dx = if dx.is_finite() { dx } else { 0.0 };
        let dy = if dy.is_finite() { dy } else { 0.0 };
        if dx == 0.0 && dy == 0.0 {
            return (true, Vec::new());
        }
        self.motion_seq += 1;
        self.cum_dx += dx;
        self.cum_dy += dy;
        let motion = Motion {
            epoch: self.focus.epoch,
            seq: self.motion_seq,
            cum_dx: self.cum_dx,
            cum_dy: self.cum_dy,
        };
        (
            true,
            vec![FocusAction::SendMotion {
                to: self.focus.host,
                motion,
            }],
        )
    }

    /// Handle a foreign software-injected mouse button event captured while grabbed.
    ///
    /// Forwards while driving or combining devices and balances previous presses across transitions.
    pub fn on_local_synthetic_button(
        &mut self,
        button: Button,
        down: bool,
    ) -> (bool, Vec<FocusAction>) {
        if !self.capture_active {
            return (false, Vec::new());
        }
        if !down {
            if let Some(target_host) = self.forwarded_buttons.remove(&button) {
                let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target_host);
                return (
                    true,
                    vec![FocusAction::SendTcp {
                        to: target_host,
                        message: Message::MouseButton {
                            epoch,
                            motion_seq,
                            cum_dx,
                            cum_dy,
                            button,
                            down: false,
                            hops: 0,
                        },
                    }],
                );
            }
            if self.released_buttons_awaiting_up.remove(&button) {
                return (true, Vec::new());
            }
            self.local_held.on_button(button, false);
            return (!self.local_pointer(), Vec::new());
        }
        self.released_buttons_awaiting_up.remove(&button);
        if self.local_pointer() {
            self.local_held.on_button(button, true);
            return (false, Vec::new());
        }
        if !self.should_forward_while_grabbed() {
            return (true, Vec::new());
        }
        let target = self.focus.host;
        self.forwarded_buttons.insert(button, target);
        let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target);
        (
            true,
            vec![FocusAction::SendTcp {
                to: target,
                message: Message::MouseButton {
                    epoch,
                    motion_seq,
                    cum_dx,
                    cum_dy,
                    button,
                    down: true,
                    hops: 0,
                },
            }],
        )
    }

    /// Handle a foreign software-injected scroll event captured while grabbed.
    ///
    /// Forwards while driving or combining devices. Never triggers `FocusTake`.
    pub fn on_local_synthetic_scroll(&mut self, ev: ScrollEvent) -> (bool, Vec<FocusAction>) {
        if !self.capture_active || self.local_pointer() {
            return (false, Vec::new());
        }
        if !self.should_forward_while_grabbed() {
            return (true, Vec::new());
        }
        let target = self.focus.host;
        let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target);
        (
            true,
            vec![FocusAction::SendTcp {
                to: target,
                message: Message::Scroll {
                    epoch,
                    motion_seq,
                    cum_dx,
                    cum_dy,
                    ev,
                    hops: 0,
                },
            }],
        )
    }

    /// Handle a foreign software-injected key event captured while grabbed (e.g., on-screen
    /// keyboard, IME, Logitech macro).
    ///
    /// Forwards while driving or combining devices and balances previous presses across transitions.
    /// Synthetic keys never trigger a focus take or the emergency hotkey.
    pub fn on_local_synthetic_key<F>(
        &mut self,
        usage: u16,
        down: bool,
        peer_os: F,
    ) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> Option<Os>,
    {
        if !self.capture_active {
            return (false, Vec::new());
        }
        if !down {
            if let Some((target_host, mapped_usage)) = self.forwarded_keys.remove(&usage) {
                let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target_host);
                return (
                    true,
                    vec![FocusAction::SendTcp {
                        to: target_host,
                        message: Message::Key {
                            epoch,
                            motion_seq,
                            cum_dx,
                            cum_dy,
                            usage: mapped_usage,
                            down: false,
                            hops: 0,
                        },
                    }],
                );
            }
            if self.released_keys_awaiting_up.remove(&usage) {
                return (true, Vec::new());
            }
            self.local_held.on_key(usage, false);
            return (!self.local_pointer(), Vec::new());
        }
        if self.released_keys_awaiting_up.contains(&usage) {
            return (true, Vec::new());
        }
        if self.local_pointer() {
            self.local_held.on_key(usage, true);
            return (false, Vec::new());
        }

        self.forward_key_down(usage, peer_os)
    }

    fn forward_key_down<F>(&mut self, usage: u16, peer_os: F) -> (bool, Vec<FocusAction>)
    where
        F: Fn(HostId) -> Option<Os>,
    {
        if let Some(&(target_host, mapped_usage)) = self.forwarded_keys.get(&usage) {
            let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target_host);
            return (
                true,
                vec![FocusAction::SendTcp {
                    to: target_host,
                    message: Message::KeyRepeat {
                        epoch,
                        motion_seq,
                        cum_dx,
                        cum_dy,
                        usage: mapped_usage,
                        hops: 0,
                    },
                }],
            );
        }

        if !self.should_forward_while_grabbed() {
            return (true, Vec::new());
        }
        let target = self.focus.host;
        let target_os = peer_os(target).unwrap_or(self.local_os);
        let mapped_usage = remap_modifier(usage, self.local_os, target_os, self.modifier_layout);
        self.forwarded_keys.insert(usage, (target, mapped_usage));
        let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(target);
        (
            true,
            vec![FocusAction::SendTcp {
                to: target,
                message: Message::Key {
                    epoch,
                    motion_seq,
                    cum_dx,
                    cum_dy,
                    usage: mapped_usage,
                    down: true,
                    hops: 0,
                },
            }],
        )
    }

    /// Emergency release on this host (`Ctrl+Alt+Shift+Esc` or backend `EmergencyRelease`):
    /// unconditionally releases forwarded inputs, takes Space-wide focus for this host, ungrabs,
    /// and broadcasts `Focus`.
    pub fn on_emergency_release(&mut self) -> Vec<FocusAction> {
        // The modifiers may stay down, and the chord must work again before they are let go. Its
        // Esc was swallowed, here or by the system's hook, and so must be its repeats and release.
        if is_emergency_hotkey(&self.observed_modifiers, hid::KEY_ESCAPE, true) {
            self.released_keys_awaiting_up.insert(hid::KEY_ESCAPE);
        }
        for seen in self.observed_modifiers.values_mut() {
            seen.used = true;
        }
        // The edges work again after the emergency release, whoever pinned the cursor.
        self.stay = false;
        let mut actions = self.release_forwarded(true);
        self.forget_pending_local();
        self.reset_forwarding_ephemeral();
        self.entry_guard = None;

        let new_epoch = self.next_epoch();
        self.set_focus(FocusState::new(self.local_host, new_epoch));
        self.last_granted_epoch = new_epoch;
        self.independent = true;
        self.emergency_released = true;
        self.emergency_epoch = new_epoch;
        self.grabbed = false;

        actions.push(FocusAction::SetGrab(false));
        actions.push(FocusAction::BroadcastTcp {
            except: None,
            message: Message::Focus {
                driver: self.focus.driver,
                host: self.local_host,
                epoch: new_epoch,
            },
        });
        actions
    }

    /// Handle an injected relative motion on the focus host whose real cursor hit an outer edge
    /// of this host's display union (`Inject::move_rel_checked` returned `blocked: Some(edge)`).
    pub fn on_injected_move_blocked<F>(
        &mut self,
        layout: &Layout,
        display_id: u32,
        x: f64,
        y: f64,
        blocked: Edge,
        is_peer_online: F,
    ) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> bool,
    {
        self.on_injected_move_blocked_at(
            self.focus.driver,
            layout,
            display_id,
            x,
            y,
            blocked,
            0,
            is_peer_online,
        )
    }

    /// Handle an injected relative motion on the focus host whose real cursor hit an outer edge
    /// at monotonic timestamp `now_ms`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_injected_move_blocked_at<F>(
        &mut self,
        from: HostId,
        layout: &Layout,
        display_id: u32,
        x: f64,
        y: f64,
        blocked: Edge,
        now_ms: u64,
        is_peer_online: F,
    ) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> bool,
    {
        self.set_injected_cursor(from, display_id, x, y);
        if !self.is_focus() || self.refuses_cursor() || self.stay() != Stay::Off {
            return Vec::new();
        }

        let Some(target) = resolve_exit_with_deadzone(
            layout,
            self.local_host,
            display_id,
            Point::new(x, y),
            blocked,
            self.corner_deadzone,
        ) else {
            return Vec::new();
        };

        if target.host == self.local_host || !is_peer_online(target.host) {
            return Vec::new();
        }

        let at_edge = self.entry_guard;
        if let Some(guard) = self.entry_guard {
            if guard.should_suppress_exit(display_id, x, y, blocked, now_ms) {
                return Vec::new();
            }
            if now_ms.saturating_sub(guard.entered_at_ms) >= CROSSING_REVERSE_COOLDOWN_MS {
                self.entry_guard = None;
            }
        }

        self.observe_exit(blocked, now_ms, at_edge);
        self.grant_focus_to(target, from)
    }

    /// Handle an incoming `Message::FocusGrant` granting focus to `to` at `(display_id, x, y)`.
    pub fn on_focus_grant(
        &mut self,
        epoch: u64,
        to: HostId,
        display_id: u32,
        x: f64,
        y: f64,
    ) -> Vec<FocusAction> {
        self.on_focus_grant_at(FocusState::new(to, epoch), display_id, x, y, 0)
    }

    /// Handle an incoming `Message::FocusGrant` at monotonic timestamp `now_ms`.
    ///
    /// Also after an emergency release here. The grant lets go of this computer's devices at most
    /// and never takes them, and the computer that sent it has already hidden its own cursor: a
    /// refusal would leave the user there with no cursor anywhere.
    pub fn on_focus_grant_at(
        &mut self,
        focus: FocusState,
        display_id: u32,
        x: f64,
        y: f64,
        now_ms: u64,
    ) -> Vec<FocusAction> {
        let epoch = focus.epoch;
        if self.refuses_cursor()
            || focus.host != self.local_host
            || focus.driver.is_nil()
            || !self.is_valid_wire_epoch(epoch)
            || !x.is_finite()
            || !y.is_finite()
        {
            return Vec::new();
        }

        let accept = self.supersedes(focus, self.focus)
            || (epoch == self.focus.epoch
                && self.focus.host == self.local_host
                && epoch > self.last_granted_epoch);
        if !accept {
            return Vec::new();
        }

        let mut actions = if self.local_pointer() {
            Vec::new()
        } else {
            self.release_held_on_focus_change()
        };

        // What this host was sending to the focus host until now: the grant may be followed by
        // an echo that says how much of it arrived (see `take_echoed_travel`).
        let sending = self.handoff_echo && !self.is_focus() && self.motion_seq > 0;
        self.left_stream = sending.then_some(LeftStream {
            to: self.focus.host,
            sent: Motion {
                epoch: self.focus.epoch,
                seq: self.motion_seq,
                cum_dx: self.cum_dx,
                cum_dy: self.cum_dy,
            },
            granted_ms: now_ms,
            turns: self.hand_turns,
        });
        self.set_focus(focus);
        self.last_granted_epoch = epoch;
        self.grabbed = false;
        self.take_pending = false;
        self.take_pending_since_ms = None;
        self.take_motion_dx = 0.0;
        self.take_motion_dy = 0.0;
        self.take_motion_window_start_ms = None;
        self.entry_guard = Some(EntryEdgeGuard::new(display_id, x, y, now_ms));
        self.last_exit = None;
        self.guard_left_display = false;
        self.last_local_cursor = (display_id, x, y);

        let pending = std::mem::take(&mut self.pending_local_events);
        self.pending_local_keys.clear();
        self.pending_local_buttons.clear();

        actions.reserve(2 + pending.len());
        actions.push(FocusAction::SetGrab(false));
        actions.push(FocusAction::WarpLocal { display_id, x, y });
        self.replay_pending(pending, &mut actions);
        actions
    }

    /// Handle a replicated `Message::Focus { host, epoch }` announcement.
    ///
    /// Applies `(epoch, host)` LWW conflict resolution, refusing to grab for an offline peer so
    /// no host can ever be trapped.
    pub fn on_focus_message<F>(
        &mut self,
        incoming: FocusState,
        is_peer_online: F,
    ) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> bool,
    {
        if !self.is_valid_wire_epoch(incoming.epoch)
            || incoming.host.is_nil()
            || incoming.driver.is_nil()
        {
            return Vec::new();
        }
        if !self.supersedes(incoming, self.focus) {
            return Vec::new();
        }
        if incoming.host != self.local_host && !is_peer_online(incoming.host) {
            return Vec::new();
        }

        // A peer joining the mesh may echo our new focus before the grant arrives on its
        // direct link. Keep capturing the trigger's up until the grant can replay both.
        if self.take_pending
            && incoming.host == self.local_host
            && incoming.driver == self.local_host
        {
            return Vec::new();
        }

        let mut actions = if !self.independent
            && !self.emergency_released
            && (incoming.host != self.focus.host
                || (!self.is_focus() && incoming.driver != self.focus.driver))
        {
            self.release_held_on_focus_change()
        } else {
            Vec::new()
        };

        self.forget_pending_local();
        self.set_focus(incoming);
        self.entry_guard = None;
        self.reset_forwarding_ephemeral();

        if incoming.host == self.local_host {
            if self.grabbed {
                self.grabbed = false;
                actions.push(FocusAction::SetGrab(false));
            }
            return actions;
        }

        if self.capture_active && !self.independent && !self.emergency_released && !self.grabbed {
            self.grabbed = true;
            actions.push(FocusAction::SetGrab(true));
        }
        actions
    }

    /// Handle an incoming `Message::FocusTake` from `from` requesting focus for `requester`.
    #[allow(clippy::too_many_arguments)]
    pub fn on_focus_take<F>(
        &mut self,
        from: HostId,
        epoch: u64,
        requester: HostId,
        display_id: u32,
        x: f64,
        y: f64,
        is_peer_online: F,
    ) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> bool,
    {
        // With Combine devices on the same message is a device call from the focus host.
        if self.combine_devices {
            return self.on_device_call(from, epoch, requester, is_peer_online);
        }
        // `FocusTake` is only valid when `combine_devices == false`. After an emergency release
        // here the cursor may still be asked away: this computer's own devices stay with it.
        if self.refuses_cursor()
            || requester == self.local_host
            || requester.is_nil()
            || !self.is_valid_wire_epoch(epoch)
            || !x.is_finite()
            || !y.is_finite()
        {
            return Vec::new();
        }

        if self.is_focus() {
            if epoch != self.focus.epoch || !is_peer_online(requester) {
                return Vec::new();
            }
            return self.grant_focus_to(
                Target {
                    host: requester,
                    display_id,
                    x,
                    y,
                },
                requester,
            );
        }

        // Not currently focus: relay at most once (only when sent directly by `requester`, so
        // `from == requester`) to prevent 3-node infinite relay loops and requester spoofing.
        if from != requester {
            return Vec::new();
        }
        let target = self.focus.host;
        if target != from && target != requester && is_peer_online(target) {
            return vec![FocusAction::SendTcp {
                to: target,
                message: Message::FocusTake {
                    epoch: self.focus.epoch,
                    requester,
                    display_id,
                    x: x as f32,
                    y: y as f32,
                },
            }];
        }

        Vec::new()
    }

    /// Handle a peer disconnect / heartbeat timeout.
    ///
    /// Drops forwarded input tracking targeting `peer` (the peer releases everything on its side
    /// on disconnect). If `peer` was the Space focus host, this host unconditionally becomes focus
    /// of itself (ungrabbing locally) and broadcasts `Focus` at `epoch + 1` so surviving hosts
    /// converge deterministically via `(epoch, host)` tie-breaking.
    pub fn on_peer_disconnected(&mut self, peer: HostId) -> Vec<FocusAction> {
        self.forget_stay_peer(peer);
        self.forwarded_keys.retain(|usage, (host, _)| {
            if *host == peer {
                self.released_keys_awaiting_up.insert(*usage);
            }
            *host != peer
        });
        self.forwarded_buttons.retain(|button, host| {
            if *host == peer {
                self.released_buttons_awaiting_up.insert(*button);
            }
            *host != peer
        });

        if self.focus.host != peer {
            return Vec::new();
        }

        let new_epoch = self.next_epoch();
        self.set_focus(FocusState::new(self.local_host, new_epoch));
        self.last_granted_epoch = new_epoch;
        self.grabbed = false;
        self.entry_guard = None;
        self.take_pending = false;
        self.take_pending_since_ms = None;
        self.take_motion_dx = 0.0;
        self.take_motion_dy = 0.0;
        self.take_motion_window_start_ms = None;

        let pending = std::mem::take(&mut self.pending_local_events);
        self.pending_local_keys.clear();
        self.pending_local_buttons.clear();

        let mut actions = Vec::with_capacity(2 + pending.len());
        actions.push(FocusAction::SetGrab(false));
        actions.push(FocusAction::BroadcastTcp {
            except: Some(peer),
            message: Message::Focus {
                driver: self.focus.driver,
                host: self.local_host,
                epoch: new_epoch,
            },
        });
        self.replay_pending(pending, &mut actions);
        actions
    }

    /// Unconditionally take local focus (e.g. `Engine::force_local` / `shutdown` / `leave_space`
    /// safety call): releases forwarded inputs, ungrabs, and broadcasts `Focus` if in a Space.
    pub fn force_local(&mut self) -> Vec<FocusAction> {
        if self.is_focus()
            && !self.grabbed
            && self.forwarded_keys.is_empty()
            && self.forwarded_buttons.is_empty()
        {
            return Vec::new();
        }
        self.on_emergency_release()
    }

    /// Hand off the cursor when this focus host loses its last display.
    pub fn on_last_display_removed(&mut self, target: Target) -> Vec<FocusAction> {
        if !self.is_focus() || target.host == self.local_host {
            return Vec::new();
        }
        self.grant_focus_to(target, self.focus.driver)
    }

    // ---- Jump keys and "stay here" ----

    /// `false` makes this host behave like 0.8.5 for both features.
    pub fn set_jump_stay(&mut self, on: bool) {
        self.jump_stay = on;
        if !on {
            self.forget_jump_stay();
            self.auto_stay = false;
        }
    }

    pub fn jump_stay_enabled(&self) -> bool {
        self.jump_stay
    }

    /// This computer's keyboard and mouse drive the cursor on another computer right now.
    pub fn drives_focus(&self) -> bool {
        !self.is_focus() && self.grabbed && self.should_forward_while_grabbed()
    }

    pub fn set_hotkeys(&mut self, hotkeys: Hotkeys) {
        self.hotkeys = hotkeys.tidy();
    }

    /// While the settings page records a new combination no hotkey fires: the page must see
    /// the keys, also the ones that are hotkeys now. The pause ends by itself at `until_ms`,
    /// so a page that never reports back cannot switch the hotkeys off for good.
    pub fn pause_hotkeys(&mut self, until_ms: Option<u64>) {
        self.hotkeys_paused_until = until_ms;
    }

    /// Tests and `SEAM_HOTKEY_MASK=off`: never press [`MASK_KEY`].
    pub fn set_hotkey_mask(&mut self, on: bool) {
        self.hotkey_mask = on;
    }

    /// The hotkey the last key event completed. The caller acts on it at once.
    pub fn take_fired_hotkey(&mut self) -> Option<HotkeyAction> {
        self.fired_hotkey.take()
    }

    fn hotkey_pressed(&mut self, usage: u16, now_ms: u64) -> Option<HotkeyAction> {
        if !self.jump_stay || keymap::is_modifier(usage) {
            return None;
        }
        if self.hotkeys_paused_until.is_some_and(|until_ms| now_ms < until_ms) {
            return None;
        }
        self.hotkeys_paused_until = None;
        // A key that was already down when the modifiers joined it is typing, not a hotkey.
        if self.local_held.held_keys().contains(&usage)
            || self.forwarded_keys.contains_key(&usage)
            || self.pending_local_keys.contains(&usage)
        {
            return None;
        }
        self.held_modifiers
            .retain(|_, pressed_ms| now_ms.saturating_sub(*pressed_ms) <= HOTKEY_MODIFIER_FRESH_MS);
        let action = self.hotkeys.action_for(self.held_modifiers.keys(), usage, self.local_os)?;
        // Held for a row of hotkeys: they stay fresh while they are being used.
        for pressed_ms in self.held_modifiers.values_mut() {
            *pressed_ms = now_ms;
        }
        Some(action)
    }

    /// Press and release [`MASK_KEY`] on every Windows computer that holds this hotkey's
    /// modifiers: this one when its keyboard types here, and each computer they were forwarded
    /// to. Otherwise their release, with the hotkey's key swallowed, looks to Windows like
    /// modifiers pressed alone. Sent as an ordinary key, so an older computer handles it too.
    fn mask_hotkey<F>(&mut self, peer_os: &F) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> Option<Os>,
    {
        let mut actions = Vec::new();
        if !self.hotkey_mask || self.held_modifiers.is_empty() {
            return actions;
        }
        if self.local_pointer() {
            if self.local_os == Os::Windows {
                for down in [true, false] {
                    actions.push(FocusAction::ReplayLocal(PendingLocalEvent::Key { usage: MASK_KEY, down }));
                }
            }
            return actions;
        }
        let holders: BTreeSet<HostId> = self
            .forwarded_keys
            .iter()
            .filter(|(usage, _)| keymap::is_modifier(**usage))
            .map(|(_, (host, _))| *host)
            .collect();
        for host in holders {
            if peer_os(host) != Some(Os::Windows) {
                continue;
            }
            let (epoch, motion_seq, cum_dx, cum_dy) = self.motion_sync_for(host);
            for down in [true, false] {
                actions.push(FocusAction::SendTcp {
                    to: host,
                    message: Message::Key { epoch, motion_seq, cum_dx, cum_dy, usage: MASK_KEY, down, hops: 0 },
                });
            }
        }
        actions
    }

    /// The computer the cursor was on before the one it is on now.
    pub fn back_host(&self) -> Option<HostId> {
        self.back_host
    }

    /// Take the cursor to `target` at once, wherever it is now, with this computer's keyboard
    /// and mouse following it: what an edge crossing does, without the edge.
    ///
    /// This computer issues the grant itself, also when the cursor is on another computer: its
    /// keyboard is the one that was pressed, and `FocusGrant` and `Focus` are all that the
    /// others need, 0.8.5 included. Two computers that move the cursor in the same instant are
    /// settled like any two focus changes, by epoch and then host ID.
    ///
    /// `target` names where the cursor lands. For this computer that is the place to put it
    /// back; for another one see [`is_jump_entry`]. Going to the computer the cursor is on
    /// changes nothing.
    pub fn jump_to<F>(&mut self, target: Target, is_available: F) -> Result<Vec<FocusAction>, JumpRefusal>
    where
        F: Fn(HostId) -> bool,
    {
        let home = target.host == self.local_host;
        if target.host == self.focus.host
            && (self.is_focus() || (self.grabbed && self.should_forward_while_grabbed()))
        {
            return Ok(Vec::new());
        }
        // A jump in the middle of a drag would let go of the button where the cursor happens
        // to be, on the strength of a key press. Refused: nothing is dropped anywhere. A button
        // that a border crossing has already let go of counts while the finger is still on it,
        // so the rule is one the user can see: no jump with a mouse button down.
        if !self.forwarded_buttons.is_empty()
            || !self.local_held.held_buttons().is_empty()
            || !self.pending_local_buttons.is_empty()
            || !self.released_buttons_awaiting_up.is_empty()
        {
            return Err(JumpRefusal::ButtonHeld);
        }
        if !home {
            if !self.capture_active {
                return Err(JumpRefusal::NoCapture);
            }
            if !is_available(target.host) {
                return Err(JumpRefusal::Unavailable);
            }
        }

        let had_pointer = self.local_pointer();
        // Keys that are down stay with the computer they were pressed for and are released
        // there; their physical release is swallowed later. That includes the hotkey's own
        // modifiers, so the new computer never sees them. A computer that kept its devices
        // home and now only claims the cursor keeps its keys.
        let mut actions = if home && had_pointer {
            Vec::new()
        } else {
            self.release_held_on_focus_change()
        };
        self.forget_pending_local();
        self.independent = false;
        self.emergency_released = false;
        let epoch = self.next_epoch();
        self.entry_guard = None;
        self.granted_by = None;
        self.own_crossing = None;
        self.reset_echo_history();
        self.reset_forwarding_ephemeral();

        if home {
            self.set_focus(FocusState::new(self.local_host, epoch));
            self.last_granted_epoch = epoch;
            self.grabbed = false;
            actions.push(FocusAction::SetGrab(false));
            if !had_pointer {
                self.last_local_cursor = (target.display_id, target.x, target.y);
                actions.push(FocusAction::WarpLocal {
                    display_id: target.display_id,
                    x: target.x,
                    y: target.y,
                });
            }
            actions.push(FocusAction::BroadcastTcp {
                except: None,
                message: Message::Focus { driver: self.local_host, host: self.local_host, epoch },
            });
            return Ok(actions);
        }

        self.set_focus(FocusState { host: target.host, epoch, driver: self.local_host });
        if !self.grabbed {
            self.grabbed = true;
            actions.push(FocusAction::SetGrab(true));
        }
        actions.push(FocusAction::SendTcp {
            to: target.host,
            message: Message::FocusGrant {
                driver: self.local_host,
                epoch,
                to: target.host,
                display_id: target.display_id,
                x: target.x as f32,
                y: target.y as f32,
            },
        });
        actions.push(FocusAction::BroadcastTcp {
            except: Some(target.host),
            message: Message::Focus { driver: self.local_host, host: target.host, epoch },
        });
        Ok(actions)
    }

    /// Whether this computer keeps the cursor against its screen edges. Only the computer the
    /// cursor is on can; the pin ends when the cursor leaves it in any way.
    pub fn stay(&self) -> Stay {
        if !self.is_focus() {
            Stay::Off
        } else if self.stay {
            Stay::On
        } else if self.auto_stay {
            Stay::Auto
        } else {
            Stay::Off
        }
    }

    /// Turn the user's pin on or off. Only the computer the cursor is on can be pinned.
    /// Returns whether [`Self::stay`] changed.
    pub fn set_stay(&mut self, on: bool) -> bool {
        let before = self.stay();
        self.stay = on && self.jump_stay && self.is_focus();
        before != self.stay()
    }

    /// A full-screen app came to the front here, or left it, and the user asked for the pin in
    /// that case. Returns whether [`Self::stay`] changed.
    pub fn set_auto_stay(&mut self, on: bool) -> bool {
        let before = self.stay();
        self.auto_stay = on && self.jump_stay;
        before != self.stay()
    }

    /// `peer` announced its pin state. Returns whether [`Self::staying_host`] changed.
    pub fn on_peer_stay(&mut self, peer: HostId, stay: Stay) -> bool {
        if !self.jump_stay || peer == self.local_host {
            return false;
        }
        let before = self.staying_host();
        self.stay_peers.insert(peer);
        match stay {
            Stay::Off => {
                if self.peer_stay.is_some_and(|(host, _)| host == peer) {
                    self.peer_stay = None;
                }
            }
            Stay::On => self.peer_stay = Some((peer, false)),
            Stay::Auto => self.peer_stay = Some((peer, true)),
        }
        before != self.staying_host()
    }

    /// `from` asks this computer to turn its pin on or off: its keyboard drives the cursor
    /// here. Only a computer whose input is accepted here may, and only while the cursor is
    /// here. Returns whether [`Self::stay`] changed.
    pub fn on_stay_request(&mut self, from: HostId, on: bool) -> bool {
        if !self.jump_stay || !self.is_focus() || !self.accepts_remote_input(from) {
            return false;
        }
        self.set_stay(on)
    }

    /// Whether `peer` runs a version that can be asked to pin its cursor.
    pub fn peer_understands_stay(&self, peer: HostId) -> bool {
        self.stay_peers.contains(&peer)
    }

    /// The link to `peer` went away: it announces itself again when it is back, and a pin
    /// there is not this computer's to remember.
    pub fn forget_stay_peer(&mut self, peer: HostId) {
        self.stay_peers.remove(&peer);
        if self.peer_stay.is_some_and(|(host, _)| host == peer) {
            self.peer_stay = None;
        }
    }

    /// The computer that keeps the cursor against its edges right now, for showing it, and
    /// whether it does so by itself (a full-screen app). Always the computer the cursor is on.
    pub fn staying_host(&self) -> Option<(HostId, bool)> {
        match self.stay() {
            Stay::On => Some((self.local_host, false)),
            Stay::Auto => Some((self.local_host, true)),
            Stay::Off => self.peer_stay.filter(|(peer, _)| *peer == self.focus.host && !self.is_focus()),
        }
    }

    fn grant_focus_to(&mut self, target: Target, driver: HostId) -> Vec<FocusAction> {
        let mut actions = if self.independent || self.emergency_released {
            Vec::new()
        } else {
            self.release_held_on_focus_change()
        };
        let new_epoch = self.next_epoch();
        self.set_focus(FocusState {
            host: target.host,
            epoch: new_epoch,
            driver,
        });
        self.entry_guard = None;
        self.granted_by = None;
        self.reset_forwarding_ephemeral();

        actions.reserve(3);
        if self.capture_active && !self.independent && !self.emergency_released {
            self.grabbed = true;
            actions.push(FocusAction::SetGrab(true));
        } else {
            self.grabbed = false;
        }
        actions.push(FocusAction::SendTcp {
            to: target.host,
            message: Message::FocusGrant {
                driver,
                epoch: new_epoch,
                to: target.host,
                display_id: target.display_id,
                x: target.x as f32,
                y: target.y as f32,
            },
        });
        actions.push(FocusAction::BroadcastTcp {
            except: Some(target.host),
            message: Message::Focus {
                driver: self.focus.driver,
                host: target.host,
                epoch: new_epoch,
            },
        });
        actions
    }

    /// Forget a request for the cursor that was never answered (see
    /// [`FOCUS_TAKE_PENDING_TIMEOUT_MS`]). Called with every input of this computer, and before
    /// another computer's `Focus` is handled: while a request is open, a `Focus` that says it was
    /// granted waits for the grant itself.
    pub fn expire_stale_take_pending(&mut self, now_ms: u64) {
        if self.take_pending {
            if let Some(since) = self.take_pending_since_ms {
                if now_ms.saturating_sub(since) >= FOCUS_TAKE_PENDING_TIMEOUT_MS {
                    self.take_pending = false;
                    self.take_pending_since_ms = None;
                    self.pending_local_events.clear();
                    self.released_keys_awaiting_up.append(&mut self.pending_local_keys);
                    self.released_buttons_awaiting_up.append(&mut self.pending_local_buttons);
                }
            }
        }
    }

    fn trigger_focus_take<F>(
        &mut self,
        event: PendingLocalEvent,
        now_ms: u64,
        is_peer_online: F,
    ) -> Vec<FocusAction>
    where
        F: Fn(HostId) -> bool,
    {
        if !self.take_pending {
            // Apply modifiers held before the trigger so e.g. Ctrl+C replays as a chord.
            for &usage in &self.pending_local_keys {
                if keymap::is_modifier(usage) {
                    self.pending_local_events.push(PendingLocalEvent::Key { usage, down: true });
                }
            }
        }
        self.push_pending_local(event);
        if self.take_pending {
            return Vec::new();
        }

        let focus_host = self.focus.host;
        let (display_id, x, y) = self.last_local_cursor;

        if !is_peer_online(focus_host) {
            // Current focus host is offline — reclaim locally immediately so user is never trapped.
            let new_epoch = self.next_epoch();
            self.set_focus(FocusState::new(self.local_host, new_epoch));
            self.last_granted_epoch = new_epoch;
            self.grabbed = false;
            self.take_pending = false;
            self.take_pending_since_ms = None;
            let pending = std::mem::take(&mut self.pending_local_events);
            self.pending_local_keys.clear();
            self.pending_local_buttons.clear();
            let mut actions = Vec::with_capacity(3 + pending.len());
            actions.push(FocusAction::SetGrab(false));
            actions.push(FocusAction::WarpLocal { display_id, x, y });
            actions.push(FocusAction::BroadcastTcp {
                except: None,
                message: Message::Focus {
                    driver: self.focus.driver,
                    host: self.local_host,
                    epoch: new_epoch,
                },
            });
            self.replay_pending(pending, &mut actions);
            return actions;
        }

        self.take_pending = true;
        self.take_pending_since_ms = Some(now_ms);
        vec![FocusAction::SendTcp {
            to: focus_host,
            message: Message::FocusTake {
                epoch: self.focus.epoch,
                requester: self.local_host,
                display_id,
                x: x as f32,
                y: y as f32,
            },
        }]
    }

    fn replay_pending(&mut self, pending: Vec<PendingLocalEvent>, actions: &mut Vec<FocusAction>) {
        for ev in pending {
            match ev {
                PendingLocalEvent::Key { usage, down } => self.local_held.on_key(usage, down),
                PendingLocalEvent::Button { button, down } => {
                    self.local_held.on_button(button, down)
                }
                _ => {}
            }
            actions.push(FocusAction::ReplayLocal(ev));
        }
    }

    fn push_pending_local(&mut self, event: PendingLocalEvent) {
        if self.pending_local_events.len() < MAX_PENDING_TAKE_EVENTS {
            self.pending_local_events.push(event);
        }
    }

    fn motion_sync_for(&self, target_host: HostId) -> (u64, u64, f64, f64) {
        if target_host == self.focus.host && !self.is_focus() {
            (self.focus.epoch, self.motion_seq, self.cum_dx, self.cum_dy)
        } else {
            (0, 0, 0.0, 0.0)
        }
    }

    /// Keys and buttons pressed while the cursor was being asked for were swallowed, and nobody
    /// will replay them now: their releases must be swallowed too.
    fn forget_pending_local(&mut self) {
        self.released_keys_awaiting_up.append(&mut self.pending_local_keys);
        self.released_buttons_awaiting_up.append(&mut self.pending_local_buttons);
    }

    fn reset_forwarding_ephemeral(&mut self) {
        self.take_pending = false;
        self.take_pending_since_ms = None;
        self.take_motion_dx = 0.0;
        self.take_motion_dy = 0.0;
        self.take_motion_window_start_ms = None;
        self.pending_local_events.clear();
        self.pending_local_keys.clear();
        self.pending_local_buttons.clear();
    }

    fn release_held_on_focus_change(&mut self) -> Vec<FocusAction> {
        let mut actions = self.release_forwarded(false);
        for release in self.local_held.drain_releases() {
            let event = match release {
                ReleaseEvent::KeyUp { usage } => {
                    self.released_keys_awaiting_up.insert(usage);
                    PendingLocalEvent::Key { usage, down: false }
                }
                ReleaseEvent::MouseButtonUp { button } => {
                    self.released_buttons_awaiting_up.insert(button);
                    PendingLocalEvent::Button {
                        button,
                        down: false,
                    }
                }
            };
            actions.push(FocusAction::ReplayLocal(event));
        }
        actions
    }

    /// The release to send behind a press that has just gone to `to`, if that press no longer
    /// counts as held there. A press is decided under the session's lock and sent after it. In
    /// between another thread can let everything go because the cursor went elsewhere, and then
    /// the release is on the wire before the press: the computer that gets them drops the release
    /// and holds the key for good. Sent once more, behind the press, the release ends it.
    pub fn release_overtaken(&self, to: HostId, press: &Message) -> Option<Message> {
        match *press {
            Message::Key { usage, down: true, .. } => {
                let held = self.forwarded_keys.values().any(|&(host, mapped)| host == to && mapped == usage);
                (!held).then(|| ReleaseEvent::KeyUp { usage }.into_message(0))
            }
            Message::MouseButton { button, down: true, .. } => (self.forwarded_buttons.get(&button) != Some(&to))
                .then(|| ReleaseEvent::MouseButtonUp { button }.into_message(0)),
            _ => None,
        }
    }

    fn release_forwarded(&mut self, send_release_all: bool) -> Vec<FocusAction> {
        let mut actions = Vec::new();
        let mut touched_hosts: BTreeSet<HostId> = BTreeSet::new();

        for (button, host) in std::mem::take(&mut self.forwarded_buttons) {
            self.released_buttons_awaiting_up.insert(button);
            if send_release_all {
                touched_hosts.insert(host);
            }
            actions.push(FocusAction::SendTcp {
                to: host,
                message: ReleaseEvent::MouseButtonUp { button }.into_message(0),
            });
        }
        for (usage, (host, mapped_usage)) in std::mem::take(&mut self.forwarded_keys) {
            self.released_keys_awaiting_up.insert(usage);
            if send_release_all {
                touched_hosts.insert(host);
            }
            actions.push(FocusAction::SendTcp {
                to: host,
                message: ReleaseEvent::KeyUp {
                    usage: mapped_usage,
                }
                .into_message(0),
            });
        }
        for host in touched_hosts {
            actions.push(FocusAction::SendTcp {
                to: host,
                message: Message::ReleaseAll,
            });
        }
        actions
    }
}

/// Decision returned by [`ReceiverTracker`] when processing an incoming remote input message.
#[derive(Debug, Clone, PartialEq)]
pub enum ReceiverDirective {
    /// Inject the event locally on this host.
    InjectLocal,
    /// This host is not currently focus (or previously relayed this key/button); relay the
    /// message to `to`. A tracked release can finish at the hop limit.
    Relay { to: HostId, hops: u8 },
    /// Drop/ignore (e.g. stale or hop limit exceeded).
    Ignore,
}

#[derive(Debug, Clone, Copy)]
struct PeerMotionCursor {
    epoch: u64,
    last_seq: u64,
    last_cum_dx: f64,
    last_cum_dy: f64,
    /// Set after a peer link drop/replacement (`PeerConnectionLost`) so a reconnecting peer in the
    /// same focus epoch neither teleports (by subtracting 0 from a large running `cum`) nor gets
    /// stuck (if it restarted cleanly from `seq = 1`).
    reconnecting: bool,
}

fn inject_if(yes: bool) -> ReceiverDirective {
    if yes { ReceiverDirective::InjectLocal } else { ReceiverDirective::Ignore }
}

#[derive(Debug, Clone, Copy)]
enum Pressed {
    Key(u16),
    Button(Button),
}

/// What is down here for one peer: pressed on its own devices, and pressed on a computer behind
/// it whose events it passes on. The same key can be down on both, and is one press here.
#[derive(Debug, Default)]
struct PeerHeld {
    own: HeldInputs,
    behind: HeldInputs,
}

impl PeerHeld {
    fn side(&mut self, hops: u8) -> (&mut HeldInputs, &mut HeldInputs) {
        if hops == 0 {
            (&mut self.own, &mut self.behind)
        } else {
            (&mut self.behind, &mut self.own)
        }
    }

    fn holds(&self, what: Pressed) -> bool {
        self.own.holds(what) || self.behind.holds(what)
    }

    fn holds_on(&self, what: Pressed, hops: u8) -> bool {
        if hops == 0 { self.own.holds(what) } else { self.behind.holds(what) }
    }

    // A different path is a fallback only if this path did not go elsewhere.
    fn matches_path(&self, what: Pressed, hops: u8, relay: Option<&RelayTarget>) -> bool {
        self.holds_on(what, hops)
            || (self.holds(what) && relay.is_none_or(|t| t.paths(hops).0.is_none()))
    }

    /// Until each release arrives, preserve its path across further emergencies.
    /// Bound the bookkeeping even if a peer never sends any releases.
    fn remember_release(&mut self, what: Pressed, hops: u8) {
        let (side, _) = self.side(hops);
        if !matches!(what, Pressed::Key(_)) || side.keys.len() < MAX_HELD_KEYS_PER_PEER {
            side.set(what, true);
        }
    }

    /// Whether the press has to reach the system: not while the other side holds the same.
    fn press(&mut self, what: Pressed, hops: u8) -> bool {
        let (side, other) = self.side(hops);
        let again = side.holds(what);
        side.set(what, true);
        again || !other.holds(what)
    }

    /// Whether the release has to reach the system: not while the other side still holds it. A
    /// release that only fits the other side's press ends that one, so nothing can stay down.
    fn release(&mut self, what: Pressed, hops: u8) -> bool {
        let (side, other) = self.side(hops);
        if side.holds(what) {
            side.set(what, false);
        } else {
            other.set(what, false);
        }
        !self.holds(what)
    }

    /// Everything as one, the way the system sees it.
    fn join(&mut self) -> &mut HeldInputs {
        self.own.keys.append(&mut self.behind.keys);
        self.own.buttons.append(&mut self.behind.buttons);
        &mut self.own
    }

    fn drain_repeating_keys(&mut self) -> Vec<ReleaseEvent> {
        // Only merge what ends here. Both sides can still hold the same modifier or button.
        self.own.keys.extend(self.behind.keys.extract_if(.., |key| !keymap::is_modifier(*key)));
        self.own.drain_repeating_keys()
    }
}

/// A forwarded press must be released at its destination. Its eventual up
/// still comes from the original path, which can be direct or itself a relay.
#[derive(Debug, Default, Clone, Copy)]
struct RelayTarget {
    direct: Option<HostId>,
    behind: Option<HostId>,
}

impl RelayTarget {
    fn paths(self, hops: u8) -> (Option<HostId>, Option<HostId>) {
        if hops == 0 { (self.direct, self.behind) } else { (self.behind, self.direct) }
    }

    fn recipients(self) -> impl Iterator<Item = HostId> {
        self.direct.into_iter().chain(self.behind.filter(|host| Some(*host) != self.direct))
    }

    fn press(&mut self, host: HostId, hops: u8) -> ReceiverDirective {
        if hops == 0 { self.direct = Some(host) } else { self.behind = Some(host) }
        ReceiverDirective::Relay { to: host, hops: hops + 1 }
    }

    fn release(&mut self, hops: u8) -> ReceiverDirective {
        let (side, other) = if hops == 0 {
            (&mut self.direct, &mut self.behind)
        } else {
            (&mut self.behind, &mut self.direct)
        };
        // Never wait for another path's up at a relay. During simultaneous
        // handoffs that path can itself be waiting for the up we owe it.
        // A lone press still needs its up if the path changed.
        let target = side.take().or_else(|| other.take());
        match target {
            Some(to) => {
                // Finish a down already sent, even if its up took a longer path.
                // We consumed the route above. Keep the limit on the wire so a
                // receiver without another matching hold cannot forward it.
                ReceiverDirective::Relay { to, hops: (hops + 1).min(MAX_RELAY_HOPS) }
            }
            None => ReceiverDirective::Ignore,
        }
    }

    fn forget_recipient(
        &mut self,
        host: HostId,
        origin: HostId,
        what: Pressed,
        drained: &mut HashMap<HostId, PeerHeld>,
    ) -> bool {
        for (hops, path) in [(0, &mut self.direct), (1, &mut self.behind)] {
            if *path == Some(host) {
                *path = None;
                drained.entry(origin).or_default().remember_release(what, hops);
            }
        }
        self.direct.is_some() || self.behind.is_some()
    }

    fn remember_paths(&self, drained: &mut PeerHeld, what: Pressed) {
        if self.direct.is_some() {
            drained.remember_release(what, 0);
        }
        if self.behind.is_some() {
            drained.remember_release(what, 1);
        }
    }
}

/// A replacement can already be used by the control thread while its loss
/// and greeting are still queued behind a press on the inject thread.
#[derive(Debug)]
struct RelayLink {
    ordered: u64,
    outbound: u64,
}

/// Pure receiver-side tracker owned exclusively by the dedicated inject thread.
///
/// Tracks:
/// - Per-peer locally injected held keys & buttons (supports simultaneous input from multiple
///   computers when `combine_devices == true`).
/// - Per-peer in-flight relayed keys & buttons so key/button releases always follow their press.
/// - Per-peer cumulative motion sequence & sums so UDP loss/reordering self-heal and TCP
///   button/key/scroll messages catch up outstanding motion without ever rewinding.
#[derive(Debug, Default)]
pub struct ReceiverTracker<T = ()> {
    held_by_peer: HashMap<HostId, PeerHeld>,
    /// Holds ended here by emergencies or recipient loss, awaiting their original releases.
    drained_by_peer: HashMap<HostId, PeerHeld>,
    /// Links in inject-queue order. The control thread can still have an old
    /// route after a loss, or already have its replacement before the next greeting.
    relay_links: BTreeMap<HostId, RelayLink>,
    relayed_keys: HashMap<(HostId, u16), RelayTarget>,
    relayed_buttons: HashMap<(HostId, Button), RelayTarget>,
    peer_motion: HashMap<HostId, PeerMotionCursor>,
    handoff: Option<Handoff>,
    /// Motion samples per peer for one epoch this host has not reached, oldest first, each with
    /// its arrival. See [`Self::hold_early_with`].
    early_motion: HashMap<HostId, VecDeque<(Motion, u64, T)>>,
}

/// A hand-off this host made after injected motion crossed an edge. See
/// [`ReceiverTracker::begin_handoff`].
#[derive(Debug, Clone, Copy)]
struct Handoff {
    old_epoch: u64,
    new_epoch: u64,
    started_ms: u64,
    /// The peer that was told how much of its motion arrived (a hand-off echo). It applies the
    /// rest itself, so nothing more of its stream is carried.
    echoed: Option<HostId>,
}

impl ReceiverTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hold_early_motion(&mut self, from: HostId, motion: Motion, epoch: u64, now_ms: u64) -> bool {
        self.hold_early_with(from, motion, epoch, now_ms, ())
    }

    pub fn take_early_motion(&mut self, epoch: u64, now_ms: u64) -> Vec<(HostId, Motion)> {
        self.take_early_with(epoch, now_ms).into_iter().map(|(from, m, ())| (from, m)).collect()
    }
}

impl FocusSession {
    /// Unknown outside the current, established local focus.
    pub fn local_input_held_at(&self, epoch: u64) -> Option<bool> {
        (self.is_focus() && self.focus.epoch == epoch && self.capture_active
            && !self.emergency_released && !self.screen_locked)
            .then(|| !self.local_held.is_empty()
                || !self.pending_local_keys.is_empty() || !self.forwarded_keys.is_empty()
                || !self.released_keys_awaiting_up.is_empty()
                || !self.pending_local_buttons.is_empty() || !self.forwarded_buttons.is_empty()
                || !self.released_buttons_awaiting_up.is_empty())
    }
}

impl<T> ReceiverTracker<T> {
    /// Pointer state for the crossing log, before handing off or releasing inputs.
    pub fn pointer_down(&self) -> bool {
        !self.relayed_buttons.is_empty() || self.held_by_peer.values().any(|h|
            !h.own.held_buttons().is_empty() || !h.behind.held_buttons().is_empty())
    }

    /// A run cannot start while a key or button is held on any input path, or until a
    /// reconnected sender has established whether it restarted its sequence.
    pub fn unheld_baseline(&self, from: HostId, epoch: u64) -> Option<Motion> {
        let p = self.peer_motion.get(&from)?;
        if p.epoch != epoch || p.reconnecting || p.last_seq == 0
            || !self.relayed_buttons.is_empty() || !self.relayed_keys.is_empty()
            || self.held_by_peer.values().any(|h| !h.own.is_empty() || !h.behind.is_empty())
        {
            return None;
        }
        Some(Motion { epoch, seq: p.last_seq, cum_dx: p.last_cum_dx, cum_dy: p.last_cum_dy })
    }

    /// Apply a cumulative [`Motion`] sample from `from` for `current_focus_epoch`.
    ///
    /// Returns `Some((dx, dy))` to inject if `motion.epoch == current_focus_epoch` and
    /// `motion.seq` is strictly newer than the last applied sequence for `(from, epoch)`.
    pub fn apply_motion(
        &mut self,
        from: HostId,
        motion: Motion,
        current_focus_epoch: u64,
    ) -> Option<(f64, f64)> {
        self.apply_observed(from, motion, current_focus_epoch).0
    }

    /// The flag distinguishes a newly accepted zero step from stale or invalid input.
    pub fn apply_observed(&mut self, from: HostId, motion: Motion, current_focus_epoch: u64)
        -> (Option<(f64, f64)>, bool)
    {
        if motion.epoch != current_focus_epoch
            || motion.seq == 0
            || !motion.cum_dx.is_finite()
            || !motion.cum_dy.is_finite()
        {
            return (None, false);
        }

        let cursor = self
            .peer_motion
            .entry(from)
            .or_insert(PeerMotionCursor {
                epoch: current_focus_epoch,
                last_seq: 0,
                last_cum_dx: 0.0,
                last_cum_dy: 0.0,
                reconnecting: false,
            });
        if cursor.epoch != current_focus_epoch {
            *cursor = PeerMotionCursor {
                epoch: current_focus_epoch,
                last_seq: 0,
                last_cum_dx: 0.0,
                last_cum_dy: 0.0,
                reconnecting: false,
            };
        }
        if cursor.reconnecting {
            cursor.reconnecting = false;
            if motion.seq <= cursor.last_seq {
                // Peer restarted its per-epoch sequence from `seq = 1` in the same epoch:
                // reset baseline so motion resumes immediately without dropping packets.
                cursor.last_seq = 0;
                cursor.last_cum_dx = 0.0;
                cursor.last_cum_dy = 0.0;
            }
            // Otherwise (`motion.seq > cursor.last_seq`, e.g. PeerLinkReplaced): keep
            // `last_cum_dx/dy` so we diff incrementally and NEVER apply the raw cumulative sum
            // as a giant teleport delta!
        }
        if motion.seq <= cursor.last_seq {
            return (None, false);
        }

        let dx = motion.cum_dx - cursor.last_cum_dx;
        let dy = motion.cum_dy - cursor.last_cum_dy;
        cursor.last_seq = motion.seq;
        cursor.last_cum_dx = motion.cum_dx;
        cursor.last_cum_dy = motion.cum_dy;

        if dx == 0.0 && dy == 0.0 {
            (None, true)
        } else {
            (Some((dx, dy)), false)
        }
    }

    /// Catch up outstanding motion carried by a TCP `MouseButton` / `Scroll` / `Key` message
    /// before injecting that event. Never rewinds if UDP has already advanced past `motion_seq`.
    pub fn catch_up_motion(
        &mut self,
        from: HostId,
        epoch: u64,
        motion_seq: u64,
        cum_dx: f64,
        cum_dy: f64,
        current_focus_epoch: u64,
    ) -> Option<(f64, f64)> {
        if motion_seq == 0 {
            return None;
        }
        self.apply_motion(
            from,
            Motion {
                epoch,
                seq: motion_seq,
                cum_dx,
                cum_dy,
            },
            current_focus_epoch,
        )
    }

    /// Clear motion cursors belonging to epochs older than `current_focus_epoch`.
    pub fn prune_old_motion(&mut self, current_focus_epoch: u64) {
        self.handoff = self
            .handoff
            .filter(|h| h.new_epoch == current_focus_epoch);
        let carried_epoch = self.handoff.map(|h| h.old_epoch);
        self.peer_motion
            .retain(|_, c| c.epoch == current_focus_epoch || Some(c.epoch) == carried_epoch);
        self.early_motion
            .retain(|_, held| held.back().is_some_and(|(m, _, _)| m.epoch >= current_focus_epoch));
    }

    /// Keep a motion sample that names a focus epoch newer than this host's. It left its sender
    /// after a hand-off whose grant (or focus announcement) is still on its way over TCP.
    /// Returns whether it was kept.
    ///
    /// The samples of the newest such epoch are kept in order, up to
    /// [`EARLY_MOTION_MAX_SAMPLES`], not only the last one. The last one alone is the right
    /// total but not the path: a hand that went 270 units in and 700 back out before the grant
    /// arrived would show as one move of 430 straight out of the entry edge, which the entry
    /// guard refuses, and the travel would be lost. Motion gets that far ahead of a grant when
    /// it travels another way (the multipath prototype with a cable beside a radio that is
    /// away) or when the grant waits for a retransmission.
    pub fn hold_early_with(
        &mut self,
        from: HostId,
        motion: Motion,
        current_focus_epoch: u64,
        now_ms: u64,
        metadata: T,
    ) -> bool {
        if motion.epoch <= current_focus_epoch
            || !wire_counter_valid(motion.epoch, current_focus_epoch, MAX_WIRE_EPOCH)
            || motion.seq == 0
            || !motion.cum_dx.is_finite()
            || !motion.cum_dy.is_finite()
        {
            return false;
        }
        let held = self.early_motion.entry(from).or_default();
        match held.back() {
            Some((last, _, _)) if (last.epoch, last.seq) >= (motion.epoch, motion.seq) => return false,
            Some((last, _, _)) if last.epoch != motion.epoch => held.clear(),
            _ => {}
        }
        if held.len() == EARLY_MOTION_MAX_SAMPLES {
            held.pop_front();
        }
        held.push_back((motion, now_ms, metadata));
        true
    }

    /// The samples held by [`Self::hold_early_with`] for `epoch`, now that this host has become
    /// its focus host, each peer's in the order they arrived. A peer's samples are dropped when
    /// its newest is older than [`EARLY_MOTION_WINDOW_MS`] or their epoch has passed.
    pub fn take_early_with(&mut self, epoch: u64, now_ms: u64) -> Vec<(HostId, Motion, T)> {
        let mut due = Vec::new();
        self.early_motion.retain(|from, held| {
            let Some(&(newest, at_ms, _)) = held.back() else {
                return false;
            };
            if newest.epoch > epoch {
                return true;
            }
            if newest.epoch == epoch && now_ms.saturating_sub(at_ms) <= EARLY_MOTION_WINDOW_MS {
                due.extend(held.drain(..).map(|(motion, _, meta)| (*from, motion, meta)));
            }
            false
        });
        due
    }

    /// This host held the cursor at `old_epoch` and has just handed it on at `new_epoch` because
    /// motion injected from a peer pushed it over an edge. Until that peer learns of the hand-off
    /// it keeps sending motion for `old_epoch`; [`Self::carry_handoff_motion`] recovers it.
    pub fn begin_handoff(&mut self, old_epoch: u64, new_epoch: u64, now_ms: u64) {
        self.handoff = Some(Handoff {
            old_epoch,
            new_epoch,
            started_ms: now_ms,
            echoed: None,
        });
    }

    /// The hand-off that has just begun sends the cursor home to `mover`, whose motion pushed it
    /// over the edge, and `mover` understands echoes. Returns the echo to send right behind the
    /// grant: `mover`'s motion stream for the old epoch as far as it was applied here. From now
    /// on nothing of that stream is carried: `mover` applies the rest itself
    /// ([`FocusSession::take_echoed_travel`]). `None` when the stream was never tracked.
    pub fn echo_handoff(&mut self, mover: HostId) -> Option<Motion> {
        let handoff = self.handoff.as_mut()?;
        let cursor = self.peer_motion.get(&mover)?;
        if cursor.epoch != handoff.old_epoch || cursor.reconnecting || cursor.last_seq == 0 {
            return None;
        }
        handoff.echoed = Some(mover);
        Some(Motion {
            epoch: cursor.epoch,
            seq: cursor.last_seq,
            cum_dx: cursor.last_cum_dx,
            cum_dy: cursor.last_cum_dy,
        })
    }

    /// Travel a peer sent for the epoch this host has just handed on, as a delta to forward to the
    /// new focus host. `None` for anything else: no hand-off in progress, focus moved again, the
    /// window ([`HANDOFF_CARRY_WINDOW_MS`]) ran out, or the sample is old or was never tracked
    /// (a first sample is never taken as a delta from zero, which would teleport the cursor).
    pub fn carry_handoff_motion(
        &mut self,
        from: HostId,
        motion: Motion,
        current_focus_epoch: u64,
        now_ms: u64,
    ) -> Option<(f64, f64)> {
        let handoff = self.handoff?;
        if current_focus_epoch != handoff.new_epoch
            || now_ms.saturating_sub(handoff.started_ms) > HANDOFF_CARRY_WINDOW_MS
        {
            self.handoff = None;
            return None;
        }
        if motion.epoch != handoff.old_epoch
            || handoff.echoed == Some(from)
            || !motion.cum_dx.is_finite()
            || !motion.cum_dy.is_finite()
        {
            return None;
        }
        let cursor = self.peer_motion.get_mut(&from)?;
        if cursor.epoch != handoff.old_epoch || cursor.reconnecting || motion.seq <= cursor.last_seq
        {
            return None;
        }
        let dx = motion.cum_dx - cursor.last_cum_dx;
        let dy = motion.cum_dy - cursor.last_cum_dy;
        cursor.last_seq = motion.seq;
        cursor.last_cum_dx = motion.cum_dx;
        cursor.last_cum_dy = motion.cum_dy;
        (dx != 0.0 || dy != 0.0).then_some((dx, dy))
    }

    fn relay_target(&self, from: HostId, release: ReleaseEvent) -> Option<&RelayTarget> {
        match release {
            ReleaseEvent::KeyUp { usage } => self.relayed_keys.get(&(from, usage)),
            ReleaseEvent::MouseButtonUp { button } => self.relayed_buttons.get(&(from, button)),
        }
    }

    fn relay_ahead(&self, peer: HostId) -> bool {
        self.relay_links.get(&peer).is_some_and(|link| link.outbound > link.ordered)
    }

    pub fn set_relay_link(&mut self, peer: HostId, connection: Option<u64>) {
        if let Some(id) = connection {
            let link = self.relay_links.entry(peer).or_insert(RelayLink { ordered: id, outbound: id });
            link.ordered = id;
        } else if !self.relay_ahead(peer) {
            self.relay_links.remove(&peer);
        }
    }

    /// Retire the old recipient before sending the first down on a replacement.
    /// Its deferred loss must still release inputs originating on the old link.
    pub fn use_relay_link(&mut self, peer: HostId, id: u64) -> bool {
        let Some(link) = self.relay_links.get_mut(&peer) else { return false };
        if id < link.outbound {
            return false;
        }
        if id > link.outbound {
            link.outbound = id;
            self.forget_relay_recipient(peer, |_| {});
        }
        true
    }

    /// Before accepting a down on the ordered input queue, end any previous
    /// hold on that path at a different destination. None refuses this press.
    pub fn prepare_press(
        &mut self,
        from: HostId,
        release: ReleaseEvent,
        hops: u8,
        local: bool,
        host: HostId,
    ) -> Option<ReceiverDirective> {
        if hops > MAX_RELAY_HOPS {
            return None;
        }
        if !local && (hops == MAX_RELAY_HOPS || host == from) {
            self.rejected_press(from, release, hops);
            return None;
        }
        let what = match release {
            ReleaseEvent::KeyUp { usage } => Pressed::Key(usage),
            ReleaseEvent::MouseButtonUp { button } => Pressed::Button(button),
        };
        let old = self.relay_target(from, release).and_then(|target| target.paths(hops).0);
        if old.is_some_and(|to| local || to != host)
            || (!local && self.held_by_peer.get(&from).is_some_and(|h| h.holds_on(what, hops)))
        {
            return self.release_tracked(from, what, hops);
        }
        Some(ReceiverDirective::Ignore)
    }

    /// A press was refused, but its up can still arrive
    /// without an epoch. Never swallow a release owed to a live press on that path.
    pub fn rejected_press(&mut self, from: HostId, release: ReleaseEvent, hops: u8) {
        if hops > MAX_RELAY_HOPS {
            return;
        }
        let what = match release {
            ReleaseEvent::KeyUp { usage: 0 } => return,
            ReleaseEvent::KeyUp { usage } => Pressed::Key(usage),
            ReleaseEvent::MouseButtonUp { button } => Pressed::Button(button),
        };
        if self.held_by_peer.get(&from).is_some_and(|held| held.holds_on(what, hops))
            || self.relay_target(from, release).is_some_and(|target| target.paths(hops).0.is_some())
        {
            return;
        }
        self.drained_by_peer.entry(from).or_default().remember_release(what, hops);
    }

    /// A late up for a press already released here is not a path change for
    /// a new press on the other side. A new down on the original path supersedes it.
    fn already_released(&mut self, from: HostId, what: Pressed, hops: u8, down: bool) -> bool {
        let Some(drained) = self.drained_by_peer.get_mut(&from) else { return false };
        let (side, _) = drained.side(hops);
        if !side.holds(what) {
            return false;
        }
        side.set(what, false);
        !down
    }

    /// Match the original path before falling back to a press on the other
    /// one. The first press may have landed here and the second elsewhere.
    fn release_tracked(&mut self, from: HostId, what: Pressed, hops: u8) -> Option<ReceiverDirective> {
        let target = match what {
            Pressed::Key(key) => self.relayed_keys.get_mut(&(from, key)),
            Pressed::Button(button) => self.relayed_buttons.get_mut(&(from, button)),
        };
        if let Some(held) = self.held_by_peer.get_mut(&from) {
            if held.matches_path(what, hops, target.as_deref()) {
                return Some(inject_if(held.release(what, hops)));
            }
        }
        let target = target?;
        let action = target.release(hops);
        if target.direct.is_none() && target.behind.is_none() {
            match what {
                Pressed::Key(key) => self.relayed_keys.remove(&(from, key)),
                Pressed::Button(button) => self.relayed_buttons.remove(&(from, button)),
            };
        }
        Some(action)
    }

    /// Decide whether an incoming `Message::Key` from `from` should be injected locally,
    /// relayed to the current focus host, or ignored.
    pub fn on_key(
        &mut self,
        from: HostId,
        usage: u16,
        down: bool,
        is_focus: bool,
        focus_host: HostId,
        hops: u8,
    ) -> ReceiverDirective {
        if usage == 0 || hops > MAX_RELAY_HOPS || self.already_released(from, Pressed::Key(usage), hops, down) {
            return ReceiverDirective::Ignore;
        }
        if !down {
            if let Some(action) = self.release_tracked(from, Pressed::Key(usage), hops) {
                return action;
            }
            // Not held locally and not previously relayed: if not focus, relay best-effort so
            //    a key-up is never dropped during a switch.
            if !is_focus && hops < MAX_RELAY_HOPS && focus_host != from {
                return ReceiverDirective::Relay {
                    to: focus_host,
                    hops: hops + 1,
                };
            }
            return ReceiverDirective::Ignore;
        }

        if is_focus {
            let held = self.held_by_peer.entry(from).or_default();
            if !held.holds(Pressed::Key(usage)) && held.own.keys.len() + held.behind.keys.len() >= MAX_HELD_KEYS_PER_PEER {
                return ReceiverDirective::Ignore;
            }
            return inject_if(held.press(Pressed::Key(usage), hops));
        }

        if hops < MAX_RELAY_HOPS && focus_host != from {
            if !self.relayed_keys.contains_key(&(from, usage)) {
                let peer_relayed = self
                    .relayed_keys
                    .keys()
                    .filter(|(origin, _)| *origin == from)
                    .count();
                if peer_relayed >= MAX_HELD_KEYS_PER_PEER {
                    return ReceiverDirective::Ignore;
                }
            }
            return self.relayed_keys.entry((from, usage)).or_default().press(focus_host, hops);
        }
        ReceiverDirective::Ignore
    }

    /// Decide how to handle an incoming `Message::KeyRepeat` from `from`.
    ///
    /// Only repeats a key that `from` already holds locally or has an active relay for (never
    /// synthesizes a brand-new held key on an unsolicited `KeyRepeat`).
    pub fn on_key_repeat(
        &mut self,
        from: HostId,
        usage: u16,
        _is_focus: bool,
        _focus_host: HostId,
        hops: u8,
    ) -> ReceiverDirective {
        if usage == 0 || hops > MAX_RELAY_HOPS
            || self.drained_by_peer.get(&from).is_some_and(|h| h.holds_on(Pressed::Key(usage), hops))
        {
            return ReceiverDirective::Ignore;
        }
        let target = self.relayed_keys.get(&(from, usage));
        if self.held_by_peer.get(&from).is_some_and(|h| h.matches_path(Pressed::Key(usage), hops, target)) {
            return ReceiverDirective::InjectLocal;
        }
        if let Some(relayed_to) = target {
            let (side, other) = relayed_to.paths(hops);
            if let Some(to) = side.or(other).filter(|_| hops < MAX_RELAY_HOPS) {
                return ReceiverDirective::Relay { to, hops: hops + 1 };
            }
        }
        ReceiverDirective::Ignore
    }

    /// Decide how to handle an incoming `Message::MouseButton` from `from`.
    pub fn on_button(
        &mut self,
        from: HostId,
        button: Button,
        down: bool,
        is_focus: bool,
        focus_host: HostId,
        hops: u8,
    ) -> ReceiverDirective {
        if hops > MAX_RELAY_HOPS || self.already_released(from, Pressed::Button(button), hops, down) {
            return ReceiverDirective::Ignore;
        }
        if !down {
            if let Some(action) = self.release_tracked(from, Pressed::Button(button), hops) {
                return action;
            }
            if !is_focus && hops < MAX_RELAY_HOPS && focus_host != from {
                return ReceiverDirective::Relay {
                    to: focus_host,
                    hops: hops + 1,
                };
            }
            return ReceiverDirective::Ignore;
        }

        if is_focus {
            let held = self.held_by_peer.entry(from).or_default();
            return inject_if(held.press(Pressed::Button(button), hops));
        }

        if hops < MAX_RELAY_HOPS && focus_host != from {
            return self.relayed_buttons.entry((from, button)).or_default().press(focus_host, hops);
        }
        ReceiverDirective::Ignore
    }

    /// Decide how to handle an incoming `Message::Scroll` from `from`.
    pub fn on_scroll(
        &mut self,
        from: HostId,
        is_focus: bool,
        focus_host: HostId,
        hops: u8,
    ) -> ReceiverDirective {
        if is_focus {
            return ReceiverDirective::InjectLocal;
        }
        if hops < MAX_RELAY_HOPS && focus_host != from {
            return ReceiverDirective::Relay {
                to: focus_host,
                hops: hops + 1,
            };
        }
        ReceiverDirective::Ignore
    }

    /// Release all locally held inputs and relayed inputs attributed to `from` on an explicit
    /// `Message::ReleaseAll`, preserving `from`'s cumulative motion cursor so subsequent motion in
    /// the same epoch does not re-apply the accumulated delta as a teleport.
    pub fn on_peer_release_all(
        &mut self,
        from: HostId,
    ) -> (Vec<ReleaseEvent>, Vec<(HostId, ReleaseEvent)>) {
        self.drain_peer_held_and_relayed(from, false)
    }

    /// Missing availability reports do not close the connection. Send ups to
    /// the live recipient and remember which physical ups can still arrive.
    /// The outbound route can be ahead of the ordered input queue.
    pub fn on_peer_lease_expired(
        &mut self,
        peer: HostId,
        connection: u64,
        release_to_peer: impl FnMut(ReleaseEvent),
    ) -> (Vec<ReleaseEvent>, Vec<(HostId, ReleaseEvent)>) {
        let Some(link) = self.relay_links.get(&peer) else { return (vec![], vec![]) };
        let from_peer = link.ordered == connection;
        if link.outbound == connection {
            self.forget_relay_recipient(peer, release_to_peer);
        }
        if from_peer {
            self.drain_peer_held_and_relayed(peer, true)
        } else {
            (vec![], vec![])
        }
    }

    /// Release all locally held inputs and relayed inputs attributed to `from` when `from`'s link
    /// drops or is replaced (`PeerConnectionLost`).
    ///
    /// Marks `from`'s cumulative motion cursor as `reconnecting` rather than erasing it so a
    /// `PeerLinkReplaced` transition in the same epoch continues diffing incrementally (no
    /// cumulative teleport), while a fresh peer restart from `seq = 1` resets cleanly.
    pub fn on_peer_release_or_disconnect(
        &mut self,
        from: HostId,
    ) -> (Vec<ReleaseEvent>, Vec<(HostId, ReleaseEvent)>)
    where
        T: Default,
    {
        // Preserve the path for a late grant, but release connection-owned telemetry.
        if let Some(held) = self.early_motion.get_mut(&from) {
            for (_, _, metadata) in held {
                *metadata = T::default();
            }
        }
        if let Some(cursor) = self.peer_motion.get_mut(&from) {
            cursor.reconnecting = true;
        }
        if !self.relay_ahead(from) {
            self.forget_relay_recipient(from, |_| {});
        }
        self.drain_peer_held_and_relayed(from, false)
    }

    fn forget_relay_recipient(&mut self, from: HostId, mut release: impl FnMut(ReleaseEvent)) {
        // This peer can also be the recipient of someone else's presses.
        // Release once per destination, even when both paths end there.
        // On disconnect the other end already does this itself.
        self.relayed_keys.retain(|&(origin, key), target| {
            if target.recipients().any(|host| host == from) {
                release(ReleaseEvent::KeyUp { usage: key });
            }
            target.forget_recipient(from, origin, Pressed::Key(key), &mut self.drained_by_peer)
        });
        self.relayed_buttons.retain(|&(origin, button), target| {
            if target.recipients().any(|host| host == from) {
                release(ReleaseEvent::MouseButtonUp { button });
            }
            target.forget_recipient(from, origin, Pressed::Button(button), &mut self.drained_by_peer)
        });
    }

    /// `from`'s control stream has brought nothing for a while, so the release of a key it
    /// holds here cannot arrive either, and the operating system would repeat that key until
    /// it does. Let go of the keys that repeat; modifiers and buttons wait for the stream or
    /// for the link's end. The late release, when it comes, finds nothing held and is ignored.
    pub fn on_peer_control_silent(
        &mut self,
        from: HostId,
    ) -> (Vec<ReleaseEvent>, Vec<(HostId, ReleaseEvent)>) {
        let local = self
            .held_by_peer
            .get_mut(&from)
            .map(PeerHeld::drain_repeating_keys)
            .unwrap_or_default();
        let mut relayed: Vec<(HostId, u16)> = self
            .relayed_keys
            .iter()
            .filter(|((origin, usage), _)| *origin == from && !seam_proto::keymap::is_modifier(*usage))
            .flat_map(|((_, usage), target)| target.recipients().map(move |host| (host, *usage)))
            .collect();
        relayed.sort_unstable();
        for (_, usage) in &relayed {
            self.relayed_keys.remove(&(from, *usage));
        }
        let relayed =
            relayed.into_iter().map(|(target, usage)| (target, ReleaseEvent::KeyUp { usage })).collect();
        (local, relayed)
    }

    fn drain_peer_held_and_relayed(
        &mut self,
        from: HostId,
        remember: bool,
    ) -> (Vec<ReleaseEvent>, Vec<(HostId, ReleaseEvent)>) {
        if !remember {
            self.drained_by_peer.remove(&from);
        }
        let local_releases = self.drain_local_peer(from, remember);

        let mut relayed_releases = Vec::new();
        let relayed_btn_keys: Vec<(HostId, Button)> = self
            .relayed_buttons
            .keys()
            .copied()
            .filter(|(origin, _)| *origin == from)
            .collect();
        for key in relayed_btn_keys {
            if let Some(target) = self.relayed_buttons.remove(&key) {
                if remember {
                    target.remember_paths(self.drained_by_peer.entry(from).or_default(), Pressed::Button(key.1));
                }
                relayed_releases.extend(target.recipients().map(|host| (host, ReleaseEvent::MouseButtonUp { button: key.1 })));
            }
        }
        let relayed_key_keys: Vec<(HostId, u16)> = self
            .relayed_keys
            .keys()
            .copied()
            .filter(|(origin, _)| *origin == from)
            .collect();
        for key in relayed_key_keys {
            if let Some(target) = self.relayed_keys.remove(&key) {
                if remember {
                    target.remember_paths(self.drained_by_peer.entry(from).or_default(), Pressed::Key(key.1));
                }
                relayed_releases.extend(target.recipients().map(|host| (host, ReleaseEvent::KeyUp { usage: key.1 })));
            }
        }

        (local_releases, relayed_releases)
    }

    /// Release forwarded inputs on emergency or sleep. A full reset also clears
    /// the pending original releases in `release_all_local`.
    pub fn release_all_relayed(&mut self) -> Vec<(HostId, ReleaseEvent)> {
        let mut releases = Vec::new();
        for ((from, usage), target) in self.relayed_keys.drain() {
            target.remember_paths(self.drained_by_peer.entry(from).or_default(), Pressed::Key(usage));
            releases.extend(target.recipients().map(|host| (host, ReleaseEvent::KeyUp { usage })));
        }
        for ((from, button), target) in self.relayed_buttons.drain() {
            target.remember_paths(self.drained_by_peer.entry(from).or_default(), Pressed::Button(button));
            releases.extend(target.recipients().map(|host| (host, ReleaseEvent::MouseButtonUp { button })));
        }
        releases
    }

    pub fn release_all_local(&mut self) -> Vec<ReleaseEvent> {
        self.peer_motion.clear();
        self.relayed_keys.clear();
        self.relayed_buttons.clear();
        self.drained_by_peer.clear();
        self.drain_local(false)
    }

    /// An emergency release can leave the same cursor epoch in use. Keep cumulative
    /// motion intact so the next report only moves the distance since the last one.
    pub fn release_held_local(&mut self) -> Vec<ReleaseEvent> {
        self.drain_local(true)
    }

    fn drain_local(&mut self, remember: bool) -> Vec<ReleaseEvent> {
        let mut all = Vec::new();
        let mut peers: Vec<HostId> = self.held_by_peer.keys().copied().collect();
        peers.sort();
        for p in peers {
            all.extend(self.drain_local_peer(p, remember));
        }
        all
    }

    fn drain_local_peer(&mut self, peer: HostId, remember: bool) -> Vec<ReleaseEvent> {
        let Some(mut held) = self.held_by_peer.remove(&peer) else { return Vec::new() };
        if remember && (!held.own.is_empty() || !held.behind.is_empty()) {
            let drained = self.drained_by_peer.entry(peer).or_default();
            for (hops, side) in [(0, &held.own), (1, &held.behind)] {
                for &key in &side.keys {
                    drained.remember_release(Pressed::Key(key), hops);
                }
                for &button in &side.buttons {
                    drained.remember_release(Pressed::Button(button), hops);
                }
            }
        }
        held.join().drain_releases()
    }
}

#[cfg(test)]
#[path = "jump_stay_tests.rs"]
mod jump_stay_tests;

#[cfg(test)]
mod tests {
    use seam_proto::{MomentumPhase, Placement, PointerDevice, ScrollPhase};
    use uuid::Uuid;

    use super::*;

    fn h(n: u128) -> HostId {
        Uuid::from_u128(n)
    }

    fn p(host: HostId, display_id: u32, gx: i32, gy: i32, w: u32, h: u32) -> Placement {
        Placement {
            host,
            display_id,
            gx,
            gy,
            w,
            h,
        }
    }

    #[test]
    fn sleep_at_the_return_edge_does_not_turn_a_wake_jitter_into_another_crossing() {
        let (mac, win) = (h(1), h(2));
        let layout = Layout::new(
            1,
            mac,
            vec![p(mac, 1, 0, 0, 800, 600), p(win, 2, 800, 0, 900, 600)],
        );
        let mut s = FocusSession::new(mac, Os::MacOs);
        s.on_local_move(&layout, Some(1), 799.0, 250.0, 4.0, 0.0, |_| true);
        s.on_focus_grant_at(FocusState::new(mac, 2), 1, 799.0, 250.0, 100);
        s.detach_input();
        s.resume_input();
        s.on_focus_message(FocusState::new(win, 3), |_| true);
        let at_seam = |s: &mut FocusSession, dx, time| {
            s.on_local_move_at(&layout, Some(1), 799.0, 250.0, dx, 0.0, time, |_| true)
                .0
        };
        assert!(!at_seam(&mut s, 1.0, 10_000));
        assert!(!s.on_local_key(hid::KEY_A, true, |_| Some(Os::Windows)).0);
        assert!(!at_seam(&mut s, 2.0, 40_000));
        assert!(!at_seam(&mut s, 2.0, 40_010));
        assert!(at_seam(&mut s, 3.0, 40_020));
    }

    #[test]
    fn click_on_the_focus_host_calls_independent_devices_except_at_the_lock_screen() {
        fn deliver(to: &mut FocusSession, from: HostId, actions: &[FocusAction]) -> Vec<FocusAction> {
            let mut out = Vec::new();
            for action in actions {
                match action {
                    FocusAction::BroadcastTcp { message: Message::Focus { host, driver, epoch }, .. } => {
                        let incoming = FocusState { host: *host, driver: *driver, epoch: *epoch };
                        out.extend(to.on_focus_message(incoming, |_| true));
                    }
                    FocusAction::BroadcastTcp {
                        message: Message::FocusTake { epoch, requester, display_id, x, y },
                        ..
                    } => out.extend(to.on_focus_take(
                        from,
                        *epoch,
                        *requester,
                        *display_id,
                        f64::from(*x),
                        f64::from(*y),
                        |_| true,
                    )),
                    other => panic!("unexpected action {other:?}"),
                }
            }
            out
        }

        let (win, mac) = (h(1), h(2));
        let mut w = FocusSession::new(win, Os::Windows);
        let mut m = FocusSession::new(mac, Os::MacOs);
        // Both restarted from a saved Space: each keeps its own devices.
        w.keep_input_local();
        m.keep_input_local();

        // The Mac shows its lock screen: a click on Windows claims focus but cannot take the
        // Mac keyboard, so a password stays on the Mac.
        m.set_screen_locked(true);
        let (suppress, click) = w.on_local_button(Button::Left, true, |_| true);
        assert!(!suppress);
        assert_eq!(w.focus(), FocusState::new(win, 1));
        assert!(deliver(&mut m, win, &click).is_empty());
        assert_eq!(m.focus(), FocusState::new(win, 1));
        assert!(m.local_pointer() && !m.is_grabbed());

        // Unlocking alone changes nothing (0.7 rule).
        m.set_screen_locked(false);
        assert!(m.local_pointer());

        // A stale call or a call from a computer that is not the focus host is ignored.
        assert!(m.on_focus_take(win, 7, win, 0, 0.0, 0.0, |_| true).is_empty());
        assert!(m.on_focus_take(h(3), 1, h(3), 0, 0.0, 0.0, |_| true).is_empty());
        assert!(m.on_focus_take(h(3), 1, win, 0, 0.0, 0.0, |_| true).is_empty());
        assert!(m.local_pointer());

        // The next click repeats the call without changing the epoch; the Mac rejoins.
        w.on_local_button(Button::Left, false, |_| true);
        let (_, click) = w.on_local_button(Button::Left, true, |_| true);
        assert_eq!(w.focus(), FocusState::new(win, 1));
        assert_eq!(click.len(), 1);
        assert_eq!(deliver(&mut m, win, &click), vec![FocusAction::SetGrab(true)]);
        assert!(!m.local_pointer() && m.is_grabbed());
        let (suppress, sent) = m.on_local_key(hid::KEY_A, true, |_| Some(Os::Windows));
        assert!(suppress);
        assert!(matches!(
            sent.as_slice(),
            [FocusAction::SendTcp { to, message: Message::Key { down: true, .. } }] if *to == win
        ));
    }

    #[test]
    fn wake_keeps_own_devices_through_remote_grant_and_return() {
        let (mac, win, third) = (h(1), h(2), h(3));
        let layout = Layout::new(
            1,
            mac,
            vec![p(mac, 1, 0, 0, 800, 600), p(win, 2, 800, 100, 900, 500)],
        );
        for combine in [true, false] {
            let mut s = FocusSession::new(mac, Os::MacOs);
            s.set_options(combine, ModifierLayout::Positional, 4.0);
            s.enter_space_as_creator();
            assert!(
                s.on_local_move(&layout, Some(1), 799.0, 250.0, 4.0, 0.0, |_| true)
                    .0
            );
            s.on_focus_grant_at(FocusState::new(mac, 3), 1, 799.0, 250.0, 10);
            s.detach_input();
            s.resume_input();
            s.on_focus_message(FocusState::new(third, 4), |_| true);
            assert!(!s.on_local_key(hid::KEY_A, true, |_| Some(Os::Windows)).0);

            // The Windows mouse enters the Mac, then drives back off its right edge.
            let grant = s.on_focus_grant_at(
                FocusState {
                    host: mac,
                    driver: win,
                    epoch: 5,
                },
                1,
                799.0,
                250.0,
                20,
            );
            assert!(!grant
                .iter()
                .any(|a| matches!(a, FocusAction::ReplayLocal(_))));
            let back = s.on_injected_move_blocked_at(
                win,
                &layout,
                1,
                799.0,
                250.0,
                Edge::Right,
                400,
                |_| true,
            );
            assert_eq!(s.active_host(), win);
            assert!(!back.contains(&FocusAction::SetGrab(true)));
            assert!(!s.is_grabbed());
            assert!(!s.on_local_key(hid::KEY_A, false, |_| Some(Os::Windows)).0);
            assert_eq!(
                s.on_local_move(&layout, Some(1), 300.0, 250.0, 10.0, 0.0, |_| true),
                (false, vec![])
            );
            assert!(
                s.on_local_move(&layout, Some(1), 799.0, 250.0, 4.0, 0.0, |_| true)
                    .0
            );
            assert!(s.is_grabbed());
        }
    }

    #[test]
    fn winning_recross_grant_places_cursor_even_when_competing_focus_arrives_first() {
        let (mac, win) = (h(1), h(2));
        let mut s = FocusSession::new(win, Os::Windows);
        s.on_focus_grant_at(
            FocusState {
                host: win,
                driver: mac,
                epoch: 2,
            },
            2,
            0.0,
            281.0,
            0,
        );
        s.on_focus_message(FocusState::new(mac, 3), |_| true);
        s.on_focus_message(FocusState::new(mac, 4), |_| true);
        let incoming = FocusState {
            host: win,
            driver: mac,
            epoch: 4,
        };
        let actions = s.on_focus_grant_at(incoming, 2, 0.0, 173.0, 1);
        assert!(actions.contains(&FocusAction::WarpLocal {
            display_id: 2,
            x: 0.0,
            y: 173.0
        }));
        assert!(s.on_focus_grant_at(incoming, 2, 0.0, 173.0, 2).is_empty());
    }

    #[test]
    fn focus_lww_epoch_then_host_id() {
        let a = h(1);
        let b = h(2);
        assert!(focus_precedes(FocusState::new(a, 2), FocusState::new(b, 1)));
        assert!(!focus_precedes(FocusState::new(b, 1), FocusState::new(a, 2)));
        assert!(focus_precedes(FocusState::new(b, 2), FocusState::new(a, 2)));
        assert!(!focus_precedes(FocusState::new(a, 2), FocusState::new(b, 2)));
        assert!(!focus_precedes(FocusState::new(b, 2), FocusState::new(b, 2)));
    }

    #[test]
    fn creator_and_joiner_converge_and_forward_keyboard_and_motion() {
        let a = h(1);
        let b = h(2);
        let mut sa = FocusSession::new(a, Os::Windows);
        let mut sb = FocusSession::new(b, Os::MacOs);

        let _ = sa.enter_space_as_creator();
        let _ = sb.enter_space_as_joiner();
        assert!(sa.is_focus());
        assert!(!sa.is_grabbed());
        assert!(sb.is_focus()); // joiner stays local until Focus arrives!
        assert!(!sb.is_grabbed());

        // B receives A's Focus(A, 1) -> B enters forward mode (grabbed).
        let actions_b = sb.on_focus_message(sa.focus(), |peer| peer == a);
        assert_eq!(actions_b, vec![FocusAction::SetGrab(true)]);
        assert!(!sb.is_focus());
        assert!(sb.is_grabbed());
        assert_eq!(sb.active_host(), a);

        // B's keyboard types on A (Mac Command -> Positional Windows Alt!).
        let (sup, actions) = sb.on_local_key(hid::KEY_LEFT_GUI, true, |peer| {
            (peer == a).then_some(Os::Windows)
        });
        assert!(sup);
        assert_eq!(
            actions,
            vec![FocusAction::SendTcp {
                to: a,
                message: Message::Key {
                    epoch: 1,
                    motion_seq: 0,
                    cum_dx: 0.0,
                    cum_dy: 0.0,
                    usage: hid::KEY_LEFT_ALT,
                    down: true,
                    hops: 0,
                }
            }]
        );

        // B's mouse moves send cumulative UDP Motion to A.
        let layout = Layout::new(
            1,
            a,
            vec![p(a, 1, 0, 0, 1920, 1080), p(b, 2, 1920, 0, 1440, 900)],
        );
        let (sup, m1) = sb.on_local_move(&layout, None, 0.0, 0.0, 10.0, -5.0, |p| p == a);
        assert!(sup);
        assert_eq!(
            m1,
            vec![FocusAction::SendMotion {
                to: a,
                motion: Motion {
                    epoch: 1,
                    seq: 1,
                    cum_dx: 10.0,
                    cum_dy: -5.0,
                }
            }]
        );
        let (sup, m2) = sb.on_local_move(&layout, None, 0.0, 0.0, 4.5, 2.5, |p| p == a);
        assert!(sup);
        assert_eq!(
            m2,
            vec![FocusAction::SendMotion {
                to: a,
                motion: Motion {
                    epoch: 1,
                    seq: 2,
                    cum_dx: 14.5,
                    cum_dy: -2.5,
                }
            }]
        );
    }

    /// The press is decided, the cursor goes to a third computer, and the release made for that
    /// is sent first. The computer in the middle passes the late press on to the third one.
    #[test]
    fn a_release_sent_ahead_of_its_press_is_sent_again_behind_it() {
        let (a, b, c) = (h(1), h(2), h(3));
        let mut sb = FocusSession::new(b, Os::Windows);
        let _ = sb.enter_space_as_joiner();
        let _ = sb.on_focus_message(FocusState::new(a, 1), |peer| peer == a || peer == c);

        let (_, press) = sb.on_local_key(hid::KEY_RIGHT_ALT, true, |_| Some(Os::Windows));
        let [FocusAction::SendTcp { to, message: press }] = &press[..] else { panic!("{press:?}") };
        assert_eq!(*to, a);
        assert_eq!(sb.release_overtaken(a, press), None, "held: nothing to repair");

        let release = sb.on_focus_message(FocusState::new(c, 2), |peer| peer == a || peer == c);
        let [FocusAction::SendTcp { to, message: release }] = &release[..] else { panic!("{release:?}") };
        assert_eq!(*to, a);

        // What `a` and `c` make of a key message of `b` that reaches `a`.
        let mut at_a = ReceiverTracker::new();
        let mut at_c = ReceiverTracker::new();
        let mut deliver = |message: &Message| {
            let Message::Key { usage, down, hops, .. } = *message else { panic!("{message:?}") };
            match at_a.on_key(b, usage, down, false, c, hops) {
                ReceiverDirective::Relay { to, hops } => {
                    assert_eq!(to, c);
                    at_c.on_key(a, usage, down, true, c, hops)
                }
                other => other,
            }
        };
        assert_eq!(deliver(release), ReceiverDirective::Ignore);
        assert_eq!(deliver(press), ReceiverDirective::InjectLocal, "the late press goes down on the third computer");

        let again = sb.release_overtaken(a, press).expect("the press is not held any more");
        assert_eq!(&again, release);
        assert_eq!(deliver(&again), ReceiverDirective::InjectLocal);
        assert!(at_c.release_all_local().is_empty(), "nothing stays down");
    }

    #[test]
    fn key_held_across_focus_change_releases_on_original_recipient() {
        let a = h(1);
        let b = h(2);
        let c = h(3);

        let mut sb = FocusSession::new(b, Os::MacOs);
        let _ = sb.enter_space_as_joiner();
        let _ = sb.on_focus_message(FocusState::new(a, 1), |peer| peer == a || peer == c);

        // B presses Option (Mac LAlt -> Positional Windows LGUI) while focus is A.
        let (sup, down_actions) = sb.on_local_key(hid::KEY_LEFT_ALT, true, |peer| match peer {
            x if x == a => Some(Os::Windows),
            x if x == c => Some(Os::MacOs),
            _ => None,
        });
        assert!(sup);
        assert!(matches!(
            &down_actions[0],
            FocusAction::SendTcp {
                to,
                message: Message::Key { usage, down: true, .. }
            } if *to == a && *usage == hid::KEY_LEFT_GUI
        ));

        // Focus moves from A to C (epoch 2): B MUST immediately release Option (LGUI) on A so it
        // is never stuck on A while focus is on C!
        let focus_c_acts =
            sb.on_focus_message(FocusState::new(c, 2), |peer| peer == a || peer == c);
        assert_eq!(sb.active_host(), c);
        assert_eq!(
            focus_c_acts,
            vec![FocusAction::SendTcp {
                to: a,
                message: Message::Key {
                    epoch: 0,
                    motion_seq: 0,
                    cum_dx: 0.0,
                    cum_dy: 0.0,
                    usage: hid::KEY_LEFT_GUI,
                    down: false,
                    hops: 0,
                }
            }]
        );

        // OS key-repeat while Option is still physically held must be suppressed (NOT delivered to C!).
        let (sup_rep, rep_acts) = sb.on_local_key(hid::KEY_LEFT_ALT, true, |peer| match peer {
            x if x == a => Some(Os::Windows),
            x if x == c => Some(Os::MacOs),
            _ => None,
        });
        assert!(sup_rep);
        assert!(rep_acts.is_empty());

        // B physically releases Option: suppressed cleanly (NOT sent twice to A or spuriously to C!).
        let (sup, up_actions) = sb.on_local_key(hid::KEY_LEFT_ALT, false, |peer| match peer {
            x if x == a => Some(Os::Windows),
            x if x == c => Some(Os::MacOs),
            _ => None,
        });
        assert!(sup);
        assert!(up_actions.is_empty());

        // And even if focus returns to B itself while a key is held toward C, FocusGrant(B)
        // immediately releases KEY_X on C, and subsequent repeat + physical release are suppressed
        // (never delivered twice to C or leaked locally on B)!
        let (sup, _) = sb.on_local_key(hid::KEY_X, true, |peer| (peer == c).then_some(Os::MacOs));
        assert!(sup);
        let grant_b_acts = sb.on_focus_grant(3, b, 2, 100.0, 100.0);
        assert!(sb.is_focus());
        assert!(grant_b_acts.contains(&FocusAction::SendTcp {
            to: c,
            message: Message::Key {
                epoch: 0,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                usage: hid::KEY_X,
                down: false,
                hops: 0,
            }
        }));
        let (sup_rep_x, rep_x) =
            sb.on_local_key(hid::KEY_X, true, |peer| (peer == c).then_some(Os::MacOs));
        assert!(sup_rep_x);
        assert!(rep_x.is_empty());
        let (sup_up_x, up_x) =
            sb.on_local_key(hid::KEY_X, false, |peer| (peer == c).then_some(Os::MacOs));
        assert!(sup_up_x);
        assert!(up_x.is_empty());
    }

    #[test]
    fn combine_devices_off_waits_for_threshold_and_replays_trigger_after_grant() {
        let a = h(1);
        let b = h(2);
        let layout = Layout::new(
            1,
            a,
            vec![p(a, 1, 0, 0, 1920, 1080), p(b, 2, 1920, 0, 1440, 900)],
        );

        let mut sa = FocusSession::new(a, Os::Windows);
        let mut sb = FocusSession::new(b, Os::MacOs);
        let _ = sa.enter_space_as_creator();
        let _ = sb.enter_space_as_joiner();
        sa.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        sb.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        sb.set_last_local_cursor(2, 320.0, 240.0);

        let _ = sb.on_focus_message(sa.focus(), |peer| peer == a);
        assert!(sb.is_grabbed());

        // Small jitter (4.0 units <= 6.0 threshold) does NOT steal focus.
        let (sup, acts) = sb.on_local_move_at(&layout, None, 0.0, 0.0, 4.0, 0.0, 100, |p| p == a);
        assert!(sup);
        assert!(acts.is_empty());

        // Additional 3.0 units within 200 ms pushes cumulative move to 7.0 > 6.0 -> triggers FocusTake!
        let (sup, acts) = sb.on_local_move_at(&layout, None, 0.0, 0.0, 3.0, 0.0, 140, |p| p == a);
        assert!(sup);
        assert_eq!(
            acts,
            vec![FocusAction::SendTcp {
                to: a,
                message: Message::FocusTake {
                    epoch: 1,
                    requester: b,
                    display_id: 2,
                    x: 320.0,
                    y: 240.0,
                }
            }]
        );

        // A receives FocusTake -> yields (grabs) and sends FocusGrant(epoch=2) to B.
        let a_acts = sa.on_focus_take(b, 1, b, 2, 320.0, 240.0, |p| p == b);
        assert!(sa.is_grabbed());
        assert_eq!(sa.active_host(), b);
        assert!(a_acts.contains(&FocusAction::SetGrab(true)));
        assert!(a_acts.contains(&FocusAction::SendTcp {
            to: b,
            message: Message::FocusGrant {
                driver: b,
                epoch: 2,
                to: b,
                display_id: 2,
                x: 320.0,
                y: 240.0,
            }
        }));

        // B receives FocusGrant -> ungrabs, warps to last cursor (320, 240), and replays the
        // accumulated triggering MoveRel(7.0, 0.0) locally!
        assert!(sb.on_focus_message(sa.focus(), |_| true).is_empty());
        assert!(sb.is_grabbed());
        let b_grant = sb.on_focus_grant(2, b, 2, 320.0, 240.0);
        assert!(!sb.is_grabbed());
        assert!(sb.is_focus());
        assert_eq!(
            b_grant,
            vec![
                FocusAction::SetGrab(false),
                FocusAction::WarpLocal {
                    display_id: 2,
                    x: 320.0,
                    y: 240.0,
                },
                FocusAction::ReplayLocal(PendingLocalEvent::MoveRel { dx: 7.0, dy: 0.0 }),
            ]
        );
    }

    #[test]
    fn focus_peer_disconnect_ungrabs_all_and_tie_breaks_by_host_id() {
        let a = h(1);
        let b = h(2);
        let c = h(3);

        let mut sb = FocusSession::new(b, Os::MacOs);
        let mut sc = FocusSession::new(c, Os::Windows);
        let _ = sb.enter_space_as_joiner();
        let _ = sc.enter_space_as_joiner();
        let _ = sb.on_focus_message(FocusState::new(a, 5), |p| p == a || p == c);
        let _ = sc.on_focus_message(FocusState::new(a, 5), |p| p == a || p == b);
        assert!(sb.is_grabbed());
        assert!(sc.is_grabbed());

        // Focus host A dies -> both B and C immediately ungrab at epoch 6 and broadcast Focus.
        let b_disc = sb.on_peer_disconnected(a);
        let c_disc = sc.on_peer_disconnected(a);
        assert!(!sb.is_grabbed());
        assert!(!sc.is_grabbed());
        assert_eq!(sb.focus(), FocusState::new(b, 6));
        assert_eq!(sc.focus(), FocusState::new(c, 6));
        assert!(b_disc.contains(&FocusAction::SetGrab(false)));
        assert!(c_disc.contains(&FocusAction::SetGrab(false)));

        // Exchange Focus(B, 6) and Focus(C, 6): C > B wins -> B grabs, C stays focus!
        let b_res = sb.on_focus_message(sc.focus(), |p| p == c);
        let c_res = sc.on_focus_message(sb.focus(), |p| p == b);
        assert_eq!(b_res, vec![FocusAction::SetGrab(true)]);
        assert!(c_res.is_empty());
        assert!(sb.is_grabbed());
        assert!(!sc.is_grabbed());
        assert_eq!(sb.active_host(), c);
        assert_eq!(sc.active_host(), c);
    }

    #[test]
    fn capped_release_consumes_each_route_once_even_with_cyclic_focus() {
        let hosts = [h(1), h(2), h(3)];
        let mut nodes = hosts.map(|_| ReceiverTracker::new());
        // Three earlier downs while the hosts disagreed on focus. The release
        // may visit each recorded destination, but cannot start another lap.
        for (i, rx) in nodes.iter_mut().enumerate() {
            let (from, to) = (hosts[(i + 2) % 3], hosts[(i + 1) % 3]);
            assert_eq!(rx.on_key(from, hid::KEY_A, true, false, to, 1),
                ReceiverDirective::Relay { to, hops: MAX_RELAY_HOPS });
        }
        for (i, rx) in nodes.iter_mut().enumerate() {
            let (from, to) = (hosts[(i + 2) % 3], hosts[(i + 1) % 3]);
            assert_eq!(rx.on_key(from, hid::KEY_A, false, false, to, MAX_RELAY_HOPS),
                ReceiverDirective::Relay { to, hops: MAX_RELAY_HOPS });
            assert!(rx.relayed_keys.is_empty());
        }
        assert_eq!(nodes[0].on_key(hosts[2], hid::KEY_A, false, false, hosts[1], MAX_RELAY_HOPS),
            ReceiverDirective::Ignore);
    }

    #[test]
    fn lost_recipients_leave_only_bounded_pending_ups_until_source_disconnects() {
        let mut rx = ReceiverTracker::new();
        let from = h(1);
        for usage in 1..=2 * MAX_HELD_KEYS_PER_PEER as u16 {
            let to = HostId::from_u128(1000 + u128::from(usage));
            rx.set_relay_link(to, Some(1));
            for path in [0, 1] {
                rx.on_key(from, usage, true, false, to, path);
                rx.on_button(from, Button::Left, true, false, to, path);
            }
            rx.set_relay_link(to, None);
            assert_eq!(rx.on_peer_release_or_disconnect(to), (vec![], vec![]));
            assert!(rx.relay_links.is_empty() && rx.relayed_keys.is_empty() && rx.relayed_buttons.is_empty());
            assert!(!rx.pointer_down());
        }
        assert_eq!(rx.drained_by_peer.len(), 1);
        let held = &rx.drained_by_peer[&from];
        for path in [&held.own, &held.behind] {
            assert_eq!(path.keys.len(), MAX_HELD_KEYS_PER_PEER);
            assert_eq!(path.buttons.len(), 1);
        }
        rx.on_peer_release_or_disconnect(from);
        assert!(rx.drained_by_peer.is_empty());
    }

    #[test]
    fn receiver_tracker_motion_loss_reorder_catchup_and_relay() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        let mut rx = ReceiverTracker::new();

        // UDP seq 1 arrives: +10, +5
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 3,
                    seq: 1,
                    cum_dx: 10.0,
                    cum_dy: 5.0
                },
                3
            ),
            Some((10.0, 5.0))
        );
        // UDP seq 2 lost! UDP seq 3 arrives with cum (35, 15) -> self-heals delta = (25, 10)!
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 3,
                    seq: 3,
                    cum_dx: 35.0,
                    cum_dy: 15.0
                },
                3
            ),
            Some((25.0, 10.0))
        );
        // Late reordered UDP seq 2 arrives -> ignored!
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 3,
                    seq: 2,
                    cum_dx: 20.0,
                    cum_dy: 8.0
                },
                3
            ),
            None
        );
        // TCP click with older motion_seq 2 -> does NOT rewind!
        assert_eq!(rx.catch_up_motion(a, 3, 2, 20.0, 8.0, 3), None);
        // UDP seq 4 lost, TCP click arrives with motion_seq 4 and cum (50, 20) -> catches up (+15, +5)!
        assert_eq!(
            rx.catch_up_motion(a, 3, 4, 50.0, 20.0, 3),
            Some((15.0, 5.0))
        );
        // Stale epoch ignored.
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 2,
                    seq: 99,
                    cum_dx: 999.0,
                    cum_dy: 999.0
                },
                3
            ),
            None
        );

        // In-flight KeyDown from A received on B while focus is C -> relays to C.
        assert_eq!(
            rx.on_key(a, hid::KEY_A, true, false, c, 0),
            ReceiverDirective::Relay { to: c, hops: 1 }
        );
        // Later KeyUp from A arrives on B even if focus moved back to A -> still relays to C!
        assert_eq!(
            rx.on_key(a, hid::KEY_A, false, false, a, 0),
            ReceiverDirective::Relay { to: c, hops: 1 }
        );

        // KeyDown injected locally on B while focus is B -> KeyUp still injects locally on B even
        // after focus moves to C!
        assert_eq!(
            rx.on_key(a, hid::KEY_LEFT_SHIFT, true, true, b, 0),
            ReceiverDirective::InjectLocal
        );
        assert_eq!(
            rx.on_key(a, hid::KEY_LEFT_SHIFT, false, false, c, 0),
            ReceiverDirective::InjectLocal
        );

        // Scroll relays when not focus, respects hop limit.
        let _ev = ScrollEvent {
            dx: 0.0,
            dy: -120.0,
            precise: false,
            device: PointerDevice::Mouse,
            phase: ScrollPhase::None,
            momentum: MomentumPhase::None,
        };
        assert_eq!(
            rx.on_scroll(a, false, c, 0),
            ReceiverDirective::Relay { to: c, hops: 1 }
        );
        assert_eq!(
            rx.on_scroll(a, false, c, MAX_RELAY_HOPS),
            ReceiverDirective::Ignore
        );
    }

    #[test]
    fn security_rejects_extreme_epochs_non_finite_coords_spoofed_focus_take_and_key_flood() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        let mut sa = FocusSession::new(a, Os::Windows);
        let _ = sa.enter_space_as_creator();
        assert_eq!(sa.focus(), FocusState::new(a, 1));

        // 1. Extreme epochs (> MAX_WIRE_EPOCH), zero epoch, nil host, and NaN/Inf coords rejected.
        assert!(sa
            .on_focus_message(FocusState::new(b, u64::MAX), |_| true)
            .is_empty());
        assert!(sa
            .on_focus_message(FocusState::new(b, MAX_WIRE_EPOCH + 1), |_| true)
            .is_empty());
        assert!(sa
            .on_focus_message(FocusState::new(HostId::nil(), 5), |_| true)
            .is_empty());
        assert!(sa
            .on_focus_grant(u64::MAX, a, 1, 10.0, 10.0)
            .is_empty());
        assert!(sa.on_focus_grant(2, a, 1, f64::NAN, 10.0).is_empty());
        assert!(sa
            .on_focus_grant(2, a, 1, 10.0, f64::INFINITY)
            .is_empty());
        assert_eq!(sa.focus(), FocusState::new(a, 1));

        // 2. FocusTake is rejected while combine_devices == true!
        assert!(sa
            .on_focus_take(b, 1, b, 2, 100.0, 100.0, |p| p == b)
            .is_empty());
        assert!(sa.is_focus());

        // Turn off combine_devices: spoofed requester relay (from != requester on non-focus)
        // and wrong-epoch / non-finite FocusTake must still be rejected.
        sa.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        assert!(sa
            .on_focus_take(b, 99, b, 2, 100.0, 100.0, |p| p == b)
            .is_empty());
        assert!(sa
            .on_focus_take(b, 1, b, 2, f64::NAN, 100.0, |p| p == b)
            .is_empty());

        // Move A to non-focus (C is focus): relaying FocusTake works for direct requester (from == requester),
        // but refuses a 2nd hop / spoofed requester (from != requester) -> prevents 3-node loop!
        let _ = sa.on_focus_message(FocusState::new(c, 2), |p| p == c || p == b);
        assert!(!sa.is_focus());
        assert!(sa
            .on_focus_take(b, 2, c, 2, 10.0, 10.0, |_| true)
            .is_empty());
        let spoofed = sa.on_focus_take(b, 2, h(99), 2, 10.0, 10.0, |_| true);
        assert!(
            spoofed.is_empty(),
            "non-focus node must not relay FocusTake when from != requester"
        );
        let legit_relay = sa.on_focus_take(b, 2, b, 2, 10.0, 10.0, |p| p == c || p == b);
        assert_eq!(legit_relay.len(), 1);

        // 3. ReceiverTracker bounds held & relayed keys per peer and rejects unsolicited KeyRepeat.
        let mut rx = ReceiverTracker::new();
        assert_eq!(
            rx.on_key_repeat(b, hid::KEY_A, true, a, 0),
            ReceiverDirective::Ignore,
            "unsolicited KeyRepeat without held KeyDown must be ignored"
        );
        assert_eq!(
            rx.on_key(b, 0, true, true, a, 0),
            ReceiverDirective::Ignore
        );
        for u in 1..=(MAX_HELD_KEYS_PER_PEER as u16) {
            assert_eq!(
                rx.on_key(b, u, true, true, a, 0),
                ReceiverDirective::InjectLocal
            );
        }
        assert_eq!(
            rx.on_key(b, (MAX_HELD_KEYS_PER_PEER as u16) + 1, true, true, a, 0),
            ReceiverDirective::Ignore,
            "keys beyond MAX_HELD_KEYS_PER_PEER must be dropped"
        );
        // Repeat for an actually held key succeeds.
        assert_eq!(
            rx.on_key_repeat(b, 1, true, a, 0),
            ReceiverDirective::InjectLocal
        );
    }

    #[test]
    fn capture_inactive_never_emits_set_grab_true_and_recovers_when_active() {
        let a = h(1);
        let b = h(2);
        let mut sb = FocusSession::new(b, Os::MacOs);
        let _ = sb.enter_space_as_joiner();
        assert!(sb.set_capture_active(false, |_| false).is_empty());
        assert!(!sb.is_capture_active());

        // Peer A holds focus at epoch 1: B must NOT grab while capture is inactive.
        let actions = sb.on_focus_message(FocusState::new(a, 1), |p| p == a);
        assert!(
            !actions.contains(&FocusAction::SetGrab(true)),
            "inactive capture must never emit SetGrab(true)"
        );
        assert!(!sb.is_grabbed());
        assert_eq!(sb.active_host(), a);

        // Local events must not be suppressed or forwarded while capture is inactive.
        let (suppress, key_actions) = sb.on_local_key(hid::KEY_A, true, |_| Some(Os::Windows));
        assert!(!suppress);
        assert!(key_actions.is_empty());

        // Once capture recovers while peer A still holds focus and is online, B grabs.
        let recover_actions = sb.set_capture_active(true, |p| p == a);
        assert_eq!(recover_actions, vec![FocusAction::SetGrab(true)]);
        assert!(sb.is_grabbed());

        // If capture later becomes inactive again, B immediately ungrabs.
        let stop_actions = sb.set_capture_active(false, |p| p == a);
        assert!(stop_actions.contains(&FocusAction::SetGrab(false)));
        assert!(!sb.is_grabbed());
    }

    #[test]
    fn combine_devices_off_ignores_slow_sensor_jitter_bare_modifiers_and_zero_scroll() {
        let a = h(1);
        let b = h(2);
        let layout = Layout::new(
            1,
            a,
            vec![p(a, 1, 0, 0, 1920, 1080), p(b, 2, 1920, 0, 1440, 900)],
        );

        let mut sb = FocusSession::new(b, Os::MacOs);
        let _ = sb.enter_space_as_joiner();
        sb.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        let _ = sb.on_focus_message(FocusState::new(a, 1), |p| p == a);
        assert!(sb.is_grabbed());

        // 1. Slow 1-px resting optical sensor drift spaced > FOCUS_TAKE_MOTION_WINDOW_MS apart
        //    must NEVER accumulate to trigger FocusTake!
        for step in 0..20 {
            let t = 1000 + step * (FOCUS_TAKE_MOTION_WINDOW_MS + 50);
            let (sup, acts) = sb.on_local_move_at(&layout, None, 0.0, 0.0, 2.0, 0.0, t, |p| p == a);
            assert!(sup);
            assert!(
                acts.is_empty(),
                "slow 2px sensor drift at step {step} must not steal focus"
            );
        }

        // Bare modifier FlagsChanged and CapsLock alone must NOT steal focus.
        for mod_usage in [
            hid::KEY_LEFT_CONTROL,
            hid::KEY_LEFT_SHIFT,
            hid::KEY_LEFT_ALT,
            hid::KEY_LEFT_GUI,
            hid::KEY_CAPS_LOCK,
        ] {
            let (sup, acts) =
                sb.on_local_key(mod_usage, true, |p| (p == a).then_some(Os::Windows));
            assert!(sup);
            assert!(
                acts.is_empty(),
                "bare modifier {mod_usage:#x} must not trigger FocusTake"
            );
            let _ = sb.on_local_key(mod_usage, false, |p| (p == a).then_some(Os::Windows));
        }

        // 3. Zero-delta trackpad MayBegin/Ended and coasting Momentum scroll must NOT steal focus.
        let zero_scroll = ScrollEvent {
            dx: 0.0,
            dy: 0.0,
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::MayBegin,
            momentum: MomentumPhase::None,
        };
        let (sup, acts) = sb.on_local_scroll(zero_scroll, |p| p == a);
        assert!(sup);
        assert!(acts.is_empty());

        let momentum_scroll = ScrollEvent {
            dx: 0.0,
            dy: -12.0,
            precise: true,
            device: PointerDevice::Trackpad,
            phase: ScrollPhase::None,
            momentum: MomentumPhase::Changed,
        };
        let (sup, acts) = sb.on_local_scroll(momentum_scroll, |p| p == a);
        assert!(sup);
        assert!(acts.is_empty());

        // 4. Genuine intentional motion (> 6 px within 200 ms) DOES trigger FocusTake.
        let t0 = 50_000;
        let (_, acts1) = sb.on_local_move_at(&layout, None, 0.0, 0.0, 4.0, 0.0, t0, |p| p == a);
        assert!(acts1.is_empty());
        let (_, acts2) =
            sb.on_local_move_at(&layout, None, 0.0, 0.0, 3.0, 0.0, t0 + 30, |p| p == a);
        assert!(
            matches!(
                acts2.as_slice(),
                [FocusAction::SendTcp {
                    message: Message::FocusTake { .. },
                    ..
                }]
            ),
            "deliberate 7px move within 30 ms must trigger FocusTake; got {acts2:?}"
        );
    }

    #[test]
    fn crossing_reverse_cooldown_prevents_edge_ping_pong_and_clears_on_inward_move_or_expiry() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        let layout = Layout::new(
            1,
            a,
            vec![
                p(a, 1, 0, 0, 1920, 1080),
                p(b, 2, 1920, 0, 1440, 900),
                p(c, 3, 3360, 0, 1920, 1080),
            ],
        );

        let mut sb = FocusSession::new(b, Os::MacOs);
        let _ = sb.enter_space_as_joiner();
        let _ = sb.on_focus_message(FocusState::new(a, 1), |p| p == a || p == c);

        // B receives FocusGrant entering at left edge (0.0, 400.0) at t = 1000 ms.
        let grant_acts = sb.on_focus_grant_at(
            FocusState {
                host: b,
                epoch: 2,
                driver: a,
            },
            2,
            0.0,
            400.0,
            1000,
        );
        assert!(sb.is_focus());
        assert!(!grant_acts.is_empty());

        // 1. Immediate reverse wobble at t = 1020 ms (< 150 ms) on Left edge must be suppressed!
        let bounce_inj =
            sb.on_injected_move_blocked_at(a, &layout, 2, 0.0, 400.0, Edge::Left, 1020, |p| {
                p == a || p == c
            });
        assert!(
            bounce_inj.is_empty(),
            "immediate reverse injected bounce must be suppressed"
        );
        assert!(sb.is_focus());

        let (sup_loc, bounce_loc) =
            sb.on_local_move_at(&layout, Some(2), 0.0, 400.0, -2.0, 0.0, 1040, |p| {
                p == a || p == c
            });
        assert!(!sup_loc);
        assert!(
            bounce_loc.is_empty(),
            "immediate reverse local bounce must be suppressed"
        );
        assert!(sb.is_focus());

        // 2. Sliding vertically along the seam (x still 0.0) does NOT clear X inward guard.
        sb.set_last_local_cursor(2, 0.0, 450.0);
        let bounce_after_slide =
            sb.on_injected_move_blocked_at(a, &layout, 2, 0.0, 450.0, Edge::Left, 1060, |p| {
                p == a || p == c
            });
        assert!(bounce_after_slide.is_empty());

        // 3. Crossing the OPPOSITE (Right) edge to C is allowed immediately even within 150 ms!
        let mut sb_fast_swipe = sb.clone();
        let swipe_c = sb_fast_swipe.on_injected_move_blocked_at(
            a,
            &layout,
            2,
            1439.0,
            450.0,
            Edge::Right,
            1070,
            |p| p == a || p == c,
        );
        assert_eq!(sb_fast_swipe.active_host(), c);
        assert!(!swipe_c.is_empty());

        // 4. Moving inward by >= CROSSING_INWARD_CLEAR_PX (10 px) clears the cooldown immediately!
        let mut sb_inward = sb.clone();
        sb_inward.set_last_local_cursor(2, 10.0, 450.0);
        let ret_inward = sb_inward.on_injected_move_blocked_at(
            a,
            &layout,
            2,
            0.0,
            450.0,
            Edge::Left,
            1080,
            |p| p == a || p == c,
        );
        assert_eq!(sb_inward.active_host(), a);
        assert!(!ret_inward.is_empty());

        // 5. After CROSSING_REVERSE_COOLDOWN_MS elapses (t = 1200 ms), crossing back is allowed
        //    even without having moved inward!
        let ret_expired = sb.on_injected_move_blocked_at(
            a,
            &layout,
            2,
            0.0,
            450.0,
            Edge::Left,
            1000 + CROSSING_REVERSE_COOLDOWN_MS,
            |p| p == a || p == c,
        );
        assert_eq!(sb.active_host(), a);
        assert!(!ret_expired.is_empty());
    }

    #[test]
    fn crossing_record_button_remains_down_until_the_physical_release() {
        let mut s = FocusSession::new(h(1), Os::MacOs);
        s.on_local_button_at(Button::Left, true, 0, |_| true);
        s.release_held_on_focus_change();
        s.observe_exit(Edge::Right, 1, None);
        assert!(s.last_exit().unwrap().button);
        s.on_local_button_at(Button::Left, false, 2, |_| true);
        s.observe_exit(Edge::Right, 3, None);
        assert!(!s.last_exit().unwrap().button);
    }

    #[test]
    fn crossing_record_keeps_the_guard_reason_that_preceded_the_grant() {
        let local = h(1);
        let peer = h(2);
        let layout = Layout::new(1, local, vec![
            Placement { host: local, display_id: 1, gx: 0, gy: 0, w: 1440, h: 900 },
            Placement { host: peer, display_id: 2, gx: 1440, gy: 0, w: 1440, h: 900 },
        ]);
        for (source, at) in [
            (Clearance::Hand, 3), (Clearance::Injection, 3), (Clearance::Echo, 3),
            (Clearance::Provisional, 3), (Clearance::Expired, 150),
            (Clearance::OtherDisplay, 3), (Clearance::Other, 3),
        ] {
            let mut s = FocusSession::new(local, Os::MacOs);
            s.on_focus_grant_at(FocusState::new(local, 5), 1, 1439.0, 450.0, 0);
            match source {
                Clearance::Hand | Clearance::Provisional => {
                    let x = if source == Clearance::Hand { 1430.0 } else { 1399.0 };
                    s.on_local_move_at(&layout, Some(1), x, 450.0, -3.0, 0.0, 2, |_| true);
                }
                Clearance::Injection => s.set_injected_cursor(peer, 1, 1430.0, 450.0),
                Clearance::Echo => s.set_injected_cursor(local, 1, 1430.0, 450.0),
                Clearance::OtherDisplay => s.set_last_local_cursor(3, 400.0, 450.0),
                Clearance::Other => s.set_last_local_cursor(1, 1430.0, 450.0),
                _ => {}
            }
            let (sent, _) = s.on_local_move_at(&layout, Some(1), 1439.0, 450.0, 1.0, 0.0, at, |_| true);
            assert!(sent);
            assert_eq!(s.last_exit(), Some(ExitObservation {
                edge: Edge::Right, clearance: source, doubted: source == Clearance::Provisional,
                continued: source == Clearance::Provisional,
                button: false,
            }));
        }
    }

    // Feed the same two hands to the beta.3 and beta.4 rules. No sleep, OS or engine
    // scheduling here: the independent variables are the locations and deltas at the tap.
    #[test]
    fn entry_guard_paired_returns_and_park_bounces() {
        for doubt in [false, true] {
            let mut held = 0;
            let mut bounced = 0;
            let mut pairs = 0;
            for (x, sign, edge) in [(0.0, 1.0, Edge::Left), (1079.0, -1.0, Edge::Right)] {
                for dt in [1, 8, 16] {
                    for step in [1.0_f64, 30.0, 400.0] {
                        for gain in [1.0, 1.5, 3.0] {
                            // Enough reports to clear the inward threshold even at one unit.
                            let count = (CROSSING_INWARD_CLEAR_PX / step).ceil() as u64;
                            let mut real = EntryEdgeGuard::new(2, x, 400.0, 0);
                            let mut stale = real;
                            let note = |guard: &mut EntryEdgeGuard, at: f64, dx: f64, ms| {
                                let at = x + sign * at;
                                if doubt {
                                    guard.note_local_report(2, at, 400.0, sign * dx, 0.0, ms)
                                } else {
                                    guard.note_cursor(2, at, 400.0)
                                }
                            };
                            for n in 1..=count {
                                note(&mut real, (step * gain * n as f64).min(1000.0), step, n * dt);
                            }
                            let back = (count + 1) * dt;
                            note(&mut real, 0.0, -step * count as f64, back);
                            held += usize::from(real.should_suppress_exit(2, x, 400.0, edge, back));

                            // A stale location at the park, followed by jitter after placement.
                            note(&mut stale, 540.0, step, dt);
                            note(&mut stale, 0.0, -gain, dt * 2);
                            bounced += usize::from(!stale.should_suppress_exit(2, x, 400.0, edge, dt * 2));
                            pairs += 1;
                        }
                    }
                }
            }
            println!("doubt={doubt}: {held}/{pairs} intended returns held, {bounced}/{pairs} bounces");
            assert_eq!((held, bounced), if doubt { (6, 18) } else { (0, 54) });
        }
    }

    #[test]
    fn review_pre_placement_park_report_must_not_disarm_entry_edge_guard() {
        // Windows (A, left) -> Mac (B, right): Mac enters at left edge (0.0, 400.0) at t = 1000.
        // Before macOS WindowServer applies the asynchronous `place_entry` event (<= 30 ms),
        // the capture tap delivers a local move still located at the old park point (720.0, 450.0).
        // That stale pre-placement location must NOT mark `inward_cleared_x = true` and disarm
        // the 150 ms reverse-bounce guard once `place_entry` lands at x = 0.0.
        let a = h(1);
        let b = h(2);
        let layout = Layout::new(
            1,
            a,
            vec![
                Placement { host: a, display_id: 1, gx: 0, gy: 0, w: 1920, h: 1080 },
                Placement { host: b, display_id: 2, gx: 1920, gy: 0, w: 1440, h: 900 },
            ],
        );

        let mut sb = FocusSession::new(b, Os::MacOs);
        let _ = sb.on_focus_grant_at(FocusState { host: b, epoch: 5, driver: b }, 2, 0.0, 400.0, 1000);
        assert!(sb.is_focus());

        // 1. Pre-placement trackpad report still located at the Mac park center (720, 450).
        let (sup_pre, acts_pre) =
            sb.on_local_move_at(&layout, Some(2), 720.0, 450.0, 15.0, 0.0, 1005, |p| p == a);
        assert!(!sup_pre);
        assert!(acts_pre.is_empty());

        // 2. Placement lands at (0.0, 400.0); 25 ms later a tiny negative jitter arrives at x = 0.
        //    Within CROSSING_REVERSE_COOLDOWN_MS (150 ms) this should still be suppressed by
        //    EntryEdgeGuard, not bounce focus back to A in 30 ms.
        let (sup_bounce, acts_bounce) =
            sb.on_local_move_at(&layout, Some(2), 0.0, 400.0, -2.0, 0.0, 1030, |p| p == a);
        assert!(
            !sup_bounce && acts_bounce.is_empty() && sb.is_focus(),
            "stale pre-placement park report disarmed EntryEdgeGuard and bounced focus back to A in 30 ms"
        );
    }

    /// The other side of the rule above: what worked before it still works the same way.
    #[test]
    fn entry_guard_still_clears_for_a_real_quick_return_and_for_a_placement_that_never_lands() {
        let a = h(1);
        let b = h(2);
        let layout = Layout::new(
            1,
            a,
            vec![
                Placement { host: a, display_id: 1, gx: 0, gy: 0, w: 1920, h: 1080 },
                Placement { host: b, display_id: 2, gx: 1920, gy: 0, w: 1440, h: 900 },
            ],
        );
        let entered = || {
            let mut sb = FocusSession::new(b, Os::MacOs);
            let _ = sb.on_focus_grant_at(FocusState { host: b, epoch: 5, driver: b }, 2, 0.0, 400.0, 1000);
            sb
        };

        // A hand that goes inward and straight back out, all within the settle time: each
        // report is where its own motion put the cursor, so the guard clears as it always did.
        let mut quick = entered();
        let (sup, acts) = quick.on_local_move_at(&layout, Some(2), 40.0, 400.0, 40.0, 0.0, 1008, |p| p == a);
        assert!(!sup && acts.is_empty());
        let (sup, acts) = quick.on_local_move_at(&layout, Some(2), 0.0, 400.0, -60.0, 0.0, 1016, |p| p == a);
        assert!(sup && !acts.is_empty() && !quick.is_focus(), "a real quick return must cross at once");

        // The first report after the placement is already far inside: one large report.
        let mut flick = entered();
        let _ = flick.on_local_move_at(&layout, Some(2), 300.0, 400.0, 300.0, 0.0, 1008, |p| p == a);
        let (sup, _) = flick.on_local_move_at(&layout, Some(2), 0.0, 400.0, -400.0, 0.0, 1016, |p| p == a);
        assert!(sup && !flick.is_focus());

        // A report at the park point after the settle time: the placement never landed and the
        // cursor is really there. It counts, as before.
        let mut never = entered();
        let at = 1000 + ENTRY_PLACEMENT_SETTLE_MS;
        let _ = never.on_local_move_at(&layout, Some(2), 720.0, 450.0, 15.0, 0.0, at, |p| p == a);
        assert_eq!(never.last_local_cursor(), (2, 720.0, 450.0));
        let (sup, _) = never.on_local_move_at(&layout, Some(2), 0.0, 400.0, -2.0, 0.0, at + 8, |p| p == a);
        assert!(sup && !never.is_focus(), "the guard was cleared by a cursor that is really far inside");

        // Several reports from before the placement, each going on from the one before (the
        // cursor moves freely from the park point), and then the placement: none of them counts.
        let mut stale = entered();
        let _ = stale.on_local_move_at(&layout, Some(2), 720.0, 450.0, 15.0, 0.0, 1004, |p| p == a);
        let _ = stale.on_local_move_at(&layout, Some(2), 735.0, 450.0, 15.0, 0.0, 1012, |p| p == a);
        let (sup, acts) = stale.on_local_move_at(&layout, Some(2), 0.0, 400.0, -2.0, 0.0, 1030, |p| p == a);
        assert!(!sup && acts.is_empty() && stale.is_focus(), "reports from before the placement disarmed the guard");
        // The same after the settle time, when the hand rested in between.
        let mut rested = entered();
        let _ = rested.on_local_move_at(&layout, Some(2), 720.0, 450.0, 15.0, 0.0, 1004, |p| p == a);
        let (sup, _) = rested.on_local_move_at(&layout, Some(2), 0.0, 400.0, -2.0, 0.0, 1100, |p| p == a);
        assert!(!sup && rested.is_focus());

        // A report far inside that its delta does not explain (reports were joined or missed),
        // and a return from there: the return goes on from it, so nothing holds it back.
        let mut joined = entered();
        let _ = joined.on_local_move_at(&layout, Some(2), 200.0, 400.0, 10.0, 0.0, 1008, |p| p == a);
        let _ = joined.on_local_move_at(&layout, Some(2), 150.0, 400.0, -50.0, 0.0, 1016, |p| p == a);
        let (sup, _) = joined.on_local_move_at(&layout, Some(2), 0.0, 400.0, -150.0, 0.0, 1024, |p| p == a);
        assert!(sup && !joined.is_focus(), "a real return after joined reports was held back");

        // An early report at the park point is still where the session has the cursor, and
        // what the injector reports afterwards counts at once.
        let mut placed = entered();
        let _ = placed.on_local_move_at(&layout, Some(2), 720.0, 450.0, 15.0, 0.0, 1005, |p| p == a);
        assert_eq!(placed.last_local_cursor(), (2, 720.0, 450.0));
        placed.set_last_local_cursor(2, 30.0, 400.0);
        let (sup, _) = placed.on_local_move_at(&layout, Some(2), 0.0, 400.0, -40.0, 0.0, 1020, |p| p == a);
        assert!(sup && !placed.is_focus());
    }

    #[test]
    fn review_accelerated_or_coalesced_inward_move_within_50ms_must_not_block_quick_return() {
        // Within ENTRY_PLACEMENT_SETTLE_MS (50 ms), pointer acceleration or X11 query_pointer
        // coalescing can yield a cursor position further inward than |dx| + 8 px (e.g. x = 25
        // with dx = 10). Once predates_placement rejects that first report, seen_x stays at 0,
        // so every further inward report (x = 45, dx = 20) also fails for the whole 50 ms and
        // a deliberate quick return to x = 0 is held back for up to 150 ms.
        let a = h(1);
        let b = h(2);
        let layout = Layout::new(
            1,
            a,
            vec![
                Placement { host: a, display_id: 1, gx: 0, gy: 0, w: 1920, h: 1080 },
                Placement { host: b, display_id: 2, gx: 1920, gy: 0, w: 1440, h: 900 },
            ],
        );
        let mut sb = FocusSession::new(b, Os::MacOs);
        let _ = sb.on_focus_grant_at(FocusState { host: b, epoch: 5, driver: b }, 2, 0.0, 400.0, 1000);

        let _ = sb.on_local_move_at(&layout, Some(2), 25.0, 400.0, 10.0, 0.0, 1008, |p| p == a);
        let _ = sb.on_local_move_at(&layout, Some(2), 45.0, 400.0, 20.0, 0.0, 1016, |p| p == a);
        let _ = sb.on_local_move_at(&layout, Some(2), 38.0, 400.0, -7.0, 0.0, 1030, |p| p == a);
        let (sup, acts) = sb.on_local_move_at(&layout, Some(2), 0.0, 400.0, -38.0, 0.0, 1055, |p| p == a);
        assert!(
            sup && !acts.is_empty() && !sb.is_focus(),
            "legitimate quick return after accelerated/coalesced inward move must not be held back"
        );
    }

    #[test]
    fn skip_refuses_local_peer_and_relayed_modifiers() {
        let mut s = FocusSession::new(h(1), Os::Windows);
        let mut rx = ReceiverTracker::new();
        let m = Motion { epoch: 7, seq: 3, cum_dx: 0.0, cum_dy: 1.0 };
        rx.apply_motion(h(2), m, 7);
        for key in [hid::KEY_A, 0xe1] {
            for (focus, hops) in [(true, 0), (true, 1), (false, 0)] {
                rx.on_key(h(3), key, true, focus, h(1), hops);
                assert!(rx.unheld_baseline(h(2), 7).is_none());
                rx.on_key(h(3), key, false, focus, h(1), hops);
                assert_eq!(rx.unheld_baseline(h(2), 7), Some(m));
            }
            s.on_local_key(key, true, |_| Some(Os::Windows));
            assert_eq!(s.local_input_held_at(s.focus().epoch), Some(true));
            s.on_local_key(key, false, |_| Some(Os::Windows));
            assert_eq!(s.local_input_held_at(s.focus().epoch), Some(false));
        }
    }

    #[test]
    fn skip_local_button_and_epoch_are_checked_before_a_run() {
        let mut session = FocusSession::new(h(1), Os::Windows);
        let epoch = session.focus().epoch;
        assert_eq!(session.local_input_held_at(epoch), Some(false));
        session.on_local_button(Button::Left, true, |_| true);
        // The first local press calls the devices into a new focus epoch.
        assert_eq!(session.local_input_held_at(epoch), None);
        let epoch = session.focus().epoch;
        assert_eq!(session.local_input_held_at(epoch), Some(true));
        assert_eq!(session.local_input_held_at(epoch + 1), None);
        session.on_local_button(Button::Left, false, |_| true);
        assert_eq!(session.local_input_held_at(epoch), Some(false));
    }

    #[test]
    fn skip_baseline_requires_known_stream_and_no_peer_or_relay_button() {
        let mut rx = ReceiverTracker::new();
        let from = h(2);
        let m = Motion { epoch: 7, seq: 3, cum_dx: 3.0, cum_dy: -1.0 };
        assert!(rx.unheld_baseline(from, 7).is_none());
        rx.apply_motion(from, m, 7);
        assert_eq!(rx.unheld_baseline(from, 7), Some(m));
        assert!(rx.unheld_baseline(from, 8).is_none());
        for (focus, hops) in [(true, 0), (true, 1), (false, 0)] {
            rx.on_button(h(3), Button::Right, true, focus, h(1), hops);
            assert!(rx.unheld_baseline(from, 7).is_none());
            rx.on_button(h(3), Button::Right, false, focus, h(1), hops);
            assert_eq!(rx.unheld_baseline(from, 7), Some(m));
        }
        rx.on_peer_release_or_disconnect(from);
        assert!(rx.unheld_baseline(from, 7).is_none());
    }

    #[test]
    fn receiver_tracker_link_replacement_and_release_all_never_teleport_cumulative_motion() {
        let a = h(1);
        let mut rx = ReceiverTracker::new();

        // Forwarder A sends seq 1..=2 accumulating cum = (2000.0, 1000.0) in epoch 5.
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 5,
                    seq: 1,
                    cum_dx: 1200.0,
                    cum_dy: 600.0,
                },
                5
            ),
            Some((1200.0, 600.0))
        );
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 5,
                    seq: 2,
                    cum_dx: 2000.0,
                    cum_dy: 1000.0,
                },
                5
            ),
            Some((800.0, 400.0))
        );

        // 1. Explicit `ReleaseAll` must NOT wipe motion cursor -> next +2 px move yields (+2, 0),
        //    NOT (+2002, +1000)!
        let _ = rx.on_peer_release_all(a);
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 5,
                    seq: 3,
                    cum_dx: 2002.0,
                    cum_dy: 1000.0,
                },
                5
            ),
            Some((2.0, 0.0))
        );

        // 2. Link replacement (`PeerConnectionLost` -> reconnect in same epoch with running seq 4)
        //    must STILL diff incrementally (+3, -1), NOT teleport by (+2005, +999)!
        let _ = rx.on_peer_release_or_disconnect(a);
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 5,
                    seq: 4,
                    cum_dx: 2005.0,
                    cum_dy: 999.0,
                },
                5
            ),
            Some((3.0, -1.0))
        );

        // 3. Peer disconnect + full restart starting fresh at seq = 1 in same epoch must NOT get
        //    stuck ignoring seq <= 4: resets baseline cleanly and applies (+5, +2)!
        let _ = rx.on_peer_release_or_disconnect(a);
        assert_eq!(
            rx.apply_motion(
                a,
                Motion {
                    epoch: 5,
                    seq: 1,
                    cum_dx: 5.0,
                    cum_dy: 2.0,
                },
                5
            ),
            Some((5.0, 2.0))
        );
    }

    #[test]
    fn focus_take_pending_expires_after_timeout_and_allows_retry() {
        let a = HostId::from_u128(1);
        let b = HostId::from_u128(2);
        let mut sb = FocusSession::new(b, Os::MacOs);
        sb.set_options(false, ModifierLayout::Positional, 0.0);
        let _ = sb.on_focus_message(FocusState::new(a, 5), |_| true);

        // First click at t=1000 sends FocusTake and marks take_pending.
        let (sup1, acts1) = sb.on_local_button_at(Button::Left, true, 1000, |_| true);
        assert!(sup1);
        assert!(acts1
            .iter()
            .any(|act| matches!(act, FocusAction::SendTcp { to, message: Message::FocusTake { .. } } if *to == a)));

        // Follow-up click at t=1100 (within timeout) is buffered, no duplicate FocusTake.
        let (sup2, acts2) = sb.on_local_button_at(Button::Right, true, 1100, |_| true);
        assert!(sup2);
        assert!(acts2.is_empty());

        // Suppose FocusTake was dropped by peer (e.g. race with SpaceOptions). After timeout
        // (>= 350 ms), next local click at t=1400 expires stale take_pending and retries FocusTake!
        let (sup3, acts3) = sb.on_local_button_at(Button::Left, true, 1400, |_| true);
        assert!(sup3);
        assert!(
            acts3
                .iter()
                .any(|act| matches!(act, FocusAction::SendTcp { to, message: Message::FocusTake { .. } } if *to == a)),
            "stale take_pending must expire after FOCUS_TAKE_PENDING_TIMEOUT_MS and allow retry"
        );
    }

    #[test]
    fn synthetic_input_forwards_when_combined_and_never_steals_focus_or_triggers_emergency() {
        let a = HostId::from_u128(1);
        let b = HostId::from_u128(2);
        let mut sb = FocusSession::new(b, Os::Windows);
        let _ = sb.on_focus_message(FocusState::new(a, 3), |_| true);

        // 1. combine_devices == true: synthetic move, button, scroll, and key all forward!
        let (sup_m, acts_m) = sb.on_local_synthetic_move(12.0, -4.0);
        assert!(sup_m);
        assert!(matches!(
            acts_m.as_slice(),
            [FocusAction::SendMotion { to, motion }] if *to == a && motion.cum_dx == 12.0 && motion.cum_dy == -4.0
        ));

        let (sup_b, acts_b) = sb.on_local_synthetic_button(Button::Left, true);
        assert!(sup_b);
        assert!(matches!(
            acts_b.as_slice(),
            [FocusAction::SendTcp { to, message: Message::MouseButton { button: Button::Left, down: true, .. } }] if *to == a
        ));

        let (sup_k, acts_k) = sb.on_local_synthetic_key(hid::KEY_A, true, |_| Some(Os::MacOs));
        assert!(sup_k);
        assert!(matches!(
            acts_k.as_slice(),
            [FocusAction::SendTcp { to, message: Message::Key { usage: hid::KEY_A, down: true, .. } }] if *to == a
        ));

        // 2. Synthetic Ctrl+Alt+Shift+Esc must NEVER trigger emergency release!
        for u in [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT, hid::KEY_ESCAPE] {
            let _ = sb.on_local_synthetic_key(u, true, |_| Some(Os::MacOs));
        }
        assert_eq!(sb.focus(), FocusState::new(a, 3));
        assert!(sb.is_grabbed());

        // 3. Switch to combine_devices == false: synthetic move/click/scroll/key must be suppressed
        //    locally and NEVER emit FocusTake, while still releasing already-forwarded keys/buttons!
        sb.set_options(false, ModifierLayout::Positional, 0.0);
        let (sup_m2, acts_m2) = sb.on_local_synthetic_move(50.0, 50.0);
        assert!(sup_m2);
        assert!(acts_m2.is_empty());

        let (sup_b2, acts_b2) = sb.on_local_synthetic_button(Button::Right, true);
        assert!(sup_b2);
        assert!(acts_b2.is_empty());

        let (sup_s2, acts_s2) = sb.on_local_synthetic_scroll(ScrollEvent {
            dx: 0.0,
            dy: 120.0,
            precise: false,
            device: seam_proto::PointerDevice::Mouse,
            phase: seam_proto::ScrollPhase::None,
            momentum: MomentumPhase::None,
        });
        assert!(sup_s2);
        assert!(acts_s2.is_empty());

        let (sup_k2, acts_k2) = sb.on_local_synthetic_key(hid::KEY_B, true, |_| Some(Os::MacOs));
        assert!(sup_k2);
        assert!(acts_k2.is_empty());

        // Previously forwarded synthetic button/key releases still deliver to A!
        let (sup_bu, acts_bu) = sb.on_local_synthetic_button(Button::Left, false);
        assert!(sup_bu);
        assert!(matches!(
            acts_bu.as_slice(),
            [FocusAction::SendTcp { to, message: Message::MouseButton { button: Button::Left, down: false, .. } }] if *to == a
        ));
        let (sup_ku, acts_ku) = sb.on_local_synthetic_key(hid::KEY_A, false, |_| Some(Os::MacOs));
        assert!(sup_ku);
        assert!(matches!(
            acts_ku.as_slice(),
            [FocusAction::SendTcp { to, message: Message::Key { usage: hid::KEY_A, down: false, .. } }] if *to == a
        ));
    }

    #[test]
    fn combine_devices_off_crossing_forwards_all_driver_devices_and_third_host_takes_focus() {
        let a = h(1);
        let b = h(2);
        let c = h(3);
        let layout = Layout::new(
            1,
            a,
            vec![
                p(a, 1, 0, 0, 1920, 1080),
                p(b, 2, 1920, 0, 1440, 900),
                p(c, 3, 3360, 0, 1920, 1080),
            ],
        );

        let mut sa = FocusSession::new(a, Os::Windows);
        let mut sb = FocusSession::new(b, Os::MacOs);
        let mut sc = FocusSession::new(c, Os::Windows);
        let _ = sa.enter_space_as_creator();
        let _ = sb.enter_space_as_joiner();
        let _ = sc.enter_space_as_joiner();
        sa.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        sb.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        sc.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);

        let _ = sb.on_focus_message(sa.focus(), |peer| peer == a || peer == c);
        let _ = sc.on_focus_message(sa.focus(), |peer| peer == a || peer == b);

        // 1. A (Windows) crosses onto B (Mac) with combine_devices == false.
        let (sup, cross_acts) =
            sa.on_local_move_at(&layout, Some(1), 1919.0, 400.0, 5.0, 0.0, 100, |p| {
                p == b || p == c
            });
        assert!(sup);
        assert!(sa.is_grabbed());
        assert!(sa.should_forward_while_grabbed());
        assert!(cross_acts.iter().any(|act| matches!(
            act,
            FocusAction::SendTcp { to, message: Message::FocusGrant { epoch: 2, .. } } if *to == b
        )));

        let _ = sb.on_focus_grant_at(
            FocusState {
                host: b,
                epoch: 2,
                driver: a,
            },
            2,
            0.0,
            400.0,
            105,
        );
        let _ = sc.on_focus_message(sa.focus(), |p| p == a || p == b);
        assert!(sb.is_focus());
        assert!(
            sb.accepts_remote_input(a),
            "B must accept input from crossing driver A"
        );

        // 2. A's mouse AND A's keyboard BOTH forward to B (never FocusTake back to A!).
        let (sup_m, m_acts) = sa.on_local_move_at(&layout, None, 0.0, 0.0, 20.0, 5.0, 120, |p| {
            p == b || p == c
        });
        assert!(sup_m);
        assert!(matches!(
            m_acts.as_slice(),
            [FocusAction::SendMotion { to, .. }] if *to == b
        ));

        let (sup_k, k_acts) =
            sa.on_local_key_at(hid::KEY_A, true, 130, |p| (p == b).then_some(Os::MacOs));
        assert!(sup_k);
        assert!(matches!(
            k_acts.as_slice(),
            [FocusAction::SendTcp { to, message: Message::Key { usage: hid::KEY_A, down: true, .. } }] if *to == b
        ));
        let (sup_ku, ku_acts) =
            sa.on_local_key_at(hid::KEY_A, false, 135, |p| (p == b).then_some(Os::MacOs));
        assert!(sup_ku);
        assert!(matches!(
            ku_acts.as_slice(),
            [FocusAction::SendTcp { to, message: Message::Key { usage: hid::KEY_A, down: false, .. } }] if *to == b
        ));

        // 3. A drives across B's right edge onto C: A continues driving C!
        let b_cross =
            sb.on_injected_move_blocked_at(a, &layout, 2, 1439.0, 400.0, Edge::Right, 300, |p| {
                p == a || p == c
            });
        assert!(sb.is_grabbed());
        assert!(
            !sb.should_forward_while_grabbed(),
            "B did not initiate the crossing"
        );
        assert!(b_cross.iter().any(|act| matches!(
            act,
            FocusAction::SendTcp { to, message: Message::FocusGrant { epoch: 3, .. } } if *to == c
        )));
        let _ = sc.on_focus_grant_at(
            FocusState {
                host: c,
                epoch: 3,
                driver: a,
            },
            3,
            0.0,
            400.0,
            305,
        );
        let _ = sa.on_focus_message(sc.focus(), |p| p == b || p == c);
        assert!(sa.should_forward_while_grabbed());
        assert!(sc.accepts_remote_input(a));

        let (sup_kc, kc_acts) =
            sa.on_local_key_at(hid::KEY_Z, true, 320, |p| (p == c).then_some(Os::Windows));
        assert!(sup_kc);
        assert!(matches!(
            kc_acts.as_slice(),
            [FocusAction::SendTcp { to, message: Message::Key { usage: hid::KEY_Z, down: true, .. } }] if *to == c
        ));

        // 4. Touching non-driver B's keyboard while cursor is on C triggers FocusTake to B!
        let (sup_b, b_take) =
            sb.on_local_key_at(hid::KEY_B, true, 340, |p| (p == c).then_some(Os::Windows));
        assert!(sup_b);
        assert!(matches!(
            b_take.as_slice(),
            [FocusAction::SendTcp { to, message: Message::FocusTake { requester, .. } }] if *to == c && *requester == b
        ));

        assert!(!sc.accepts_remote_input(b));
        let _ = sc.on_focus_take(b, 3, b, 2, 100.0, 100.0, |_| true);
        assert_eq!(sc.focus(), FocusState::new(b, 4));
        let _ = sb.on_focus_grant_at(sc.focus(), 2, 100.0, 100.0, 345);
        let _ = sa.on_focus_message(sc.focus(), |_| true);
        assert!(!sa.should_forward_while_grabbed());
        assert!(!sb.accepts_remote_input(a));

        // 5. Emergency hotkey Ctrl+Alt+Shift+Esc still works from A even while holding modifiers!
        for mod_key in [
            hid::KEY_LEFT_CONTROL,
            hid::KEY_LEFT_ALT,
            hid::KEY_LEFT_SHIFT,
        ] {
            let _ = sa.on_local_key_at(mod_key, true, 350, |p| (p == c).then_some(Os::Windows));
        }
        let (sup_em, em_acts) = sa.on_local_key_at(hid::KEY_ESCAPE, true, 355, |p| {
            (p == c).then_some(Os::Windows)
        });
        assert!(sup_em);
        assert!(sa.is_focus());
        assert!(!sa.is_grabbed());
        assert!(em_acts.contains(&FocusAction::SetGrab(false)));
    }

    #[test]
    fn emergency_release_blocks_remote_regrab_via_focus_grant_and_device_call() {
        let a = HostId::from_u128(1);
        let b = HostId::from_u128(2);
        let mut sa = FocusSession::new(a, Os::Windows);
        sa.set_options(true, ModifierLayout::Positional, 4.0);
        let _ = sa.enter_space_as_joiner();

        // Peer B holds focus and A is grabbed.
        let _ = sa.on_focus_message(FocusState::new(b, 5), |p| p == b);
        assert!(sa.is_grabbed());
        assert!(!sa.local_pointer());

        // Trigger Ctrl+Alt+Shift+Esc on A.
        for mod_key in [
            hid::KEY_LEFT_CONTROL,
            hid::KEY_LEFT_ALT,
            hid::KEY_LEFT_SHIFT,
        ] {
            let _ = sa.on_local_key_at(mod_key, true, 10, |p| (p == b).then_some(Os::MacOs));
        }
        let (sup, em_acts) = sa.on_local_key_at(hid::KEY_ESCAPE, true, 15, |p| {
            (p == b).then_some(Os::MacOs)
        });
        assert!(sup);
        assert!(!sa.is_grabbed());
        assert!(sa.local_pointer());
        assert!(em_acts.contains(&FocusAction::SetGrab(false)));
        let epoch_after_em = sa.focus().epoch;

        // 1. Malicious peer sends Focus naming itself at a higher epoch: must NOT re-grab A.
        let focus_acts = sa.on_focus_message(FocusState::new(b, epoch_after_em + 1), |p| p == b);
        assert!(!sa.is_grabbed(), "Focus message must not re-grab after emergency release");
        assert!(sa.local_pointer());
        assert!(!focus_acts.contains(&FocusAction::SetGrab(true)));

        // 2. Malicious peer follows up with a device call (FocusTake with combine_devices=true):
        // must NOT end emergency release or re-grab A.
        let call_acts = sa.on_focus_take(b, epoch_after_em + 1, b, 0, 0.0, 0.0, |p| p == b);
        assert!(!sa.is_grabbed(), "device call must not re-grab after emergency release");
        assert!(sa.local_pointer());
        assert!(call_acts.is_empty());

        // 3. The cursor is sent to A (B's user crosses the border or presses a jump key). B hides
        // its own cursor with that, so A takes it: a refusal would leave B's user without any
        // (0.8.0 to 0.8.6-beta.1 did). It neither ends the emergency state nor grabs A.
        let grant_acts = sa.on_focus_grant_at(
            FocusState {
                host: a,
                driver: b,
                epoch: epoch_after_em + 2,
            },
            1,
            500.0,
            500.0,
            20,
        );
        assert!(grant_acts.contains(&FocusAction::SetGrab(false)) && !grant_acts.contains(&FocusAction::SetGrab(true)));
        assert!(sa.is_focus(), "the cursor is where it was sent");
        assert!(sa.is_emergency_released());
        assert!(!sa.is_grabbed());
        assert!(sa.local_pointer());

        // Even after FocusGrant, another Focus + device call still cannot grab A.
        let _ = sa.on_focus_message(FocusState::new(b, epoch_after_em + 3), |p| p == b);
        let call_acts2 = sa.on_focus_take(b, epoch_after_em + 3, b, 0, 0.0, 0.0, |p| p == b);
        assert!(!sa.is_grabbed());
        assert!(call_acts2.is_empty());

        // 4. With combine_devices = false, FocusTake from peer must not disturb emergency state.
        sa.set_options(false, ModifierLayout::Positional, 4.0);
        let take_acts = sa.on_focus_take(b, sa.focus().epoch, b, 2, 100.0, 100.0, |p| p == b);
        assert!(take_acts.is_empty());
        assert!(!sa.is_grabbed());

        // 5. Hotkey works repeatedly even while already local/ungrabbed/emergency-released.
        for mod_key in [
            hid::KEY_LEFT_CONTROL,
            hid::KEY_LEFT_ALT,
            hid::KEY_LEFT_SHIFT,
        ] {
            let _ = sa.on_local_key_at(mod_key, true, 30, |p| (p == b).then_some(Os::MacOs));
        }
        let (sup2, em_acts2) = sa.on_local_key_at(hid::KEY_ESCAPE, true, 35, |p| {
            (p == b).then_some(Os::MacOs)
        });
        assert!(sup2, "emergency hotkey must work repeatedly in every state");
        assert!(em_acts2.contains(&FocusAction::SetGrab(false)));
        assert!(!sa.is_grabbed());
        assert!(sa.is_focus());
    }

    #[test]
    fn emergency_release_ends_only_on_local_edge_crossing_or_combine_click() {
        let a = HostId::from_u128(1);
        let b = HostId::from_u128(2);
        let layout = Layout {
            version: 1,
            updated_by: a,
            placements: vec![
                p(a, 1, 0, 0, 1920, 1080),
                p(b, 2, 1920, 0, 1920, 1080),
            ],
            host_locks: Default::default(),
        };

        // Case 1: Local click with combine_devices = true makes this host the caller and exits
        // emergency release.
        let mut sa = FocusSession::new(a, Os::Windows);
        sa.set_options(true, ModifierLayout::Positional, 4.0);
        let _ = sa.enter_space_as_joiner();
        let _ = sa.on_focus_message(FocusState::new(b, 5), |p| p == b);
        let _ = sa.on_emergency_release();
        let e1 = sa.focus().epoch;

        // Peer tries to take over; A stays ungrabbed.
        let _ = sa.on_focus_message(FocusState::new(b, e1 + 1), |p| p == b);
        assert!(!sa.is_grabbed());

        // Deliberate local click on A with combine_devices = true: A claims focus and calls devices.
        let (sup, click_acts) = sa.on_local_button_at(Button::Left, true, 50, |p| p == b);
        assert!(!sup);
        assert!(sa.is_focus());
        assert!(click_acts.iter().any(|act| matches!(
            act,
            FocusAction::BroadcastTcp { message: Message::FocusTake { requester, .. }, .. } if *requester == a
        )));
        let e2 = sa.focus().epoch;

        // Now that A deliberately rejoined, a subsequent Focus from B grabs normally.
        let _ = sa.on_focus_message(FocusState::new(b, e2 + 1), |p| p == b);
        assert!(sa.is_grabbed());

        // Case 2: Local edge crossing exits emergency release and grants focus to B.
        let _ = sa.on_emergency_release();
        assert!(!sa.is_grabbed());
        sa.set_last_local_cursor(1, 1900.0, 500.0);
        let (sup_cross, cross_acts) = sa.on_local_move_at(
            &layout,
            Some(1),
            1919.0,
            500.0,
            10.0,
            0.0,
            100,
            |p| p == b,
        );
        assert!(sup_cross);
        assert!(sa.is_grabbed());
        assert!(cross_acts.iter().any(|act| matches!(
            act,
            FocusAction::SendTcp { to, message: Message::FocusGrant { .. } } if *to == b
        )));

        // Case 3: Local click with combine_devices = false does NOT clear emergency release.
        sa.set_options(false, ModifierLayout::Positional, 4.0);
        let _ = sa.on_emergency_release();
        let e3 = sa.focus().epoch;
        let _ = sa.on_focus_message(FocusState::new(b, e3 + 1), |p| p == b);
        let _ = sa.on_local_button_at(Button::Left, true, 200, |p| p == b);
        let _ = sa.on_focus_message(FocusState::new(b, e3 + 2), |p| p == b);
        assert!(!sa.is_grabbed(), "click with combine_devices=false must not clear emergency release");
    }

    #[test]
    fn ceiling_and_jump_epochs_and_sleep_fences_are_rejected() {
        let a = h(1);
        let b = h(2);
        let mut sa = FocusSession::new(a, Os::Windows);
        let _ = sa.enter_space_as_creator(); // epoch = 1

        // Exactly MAX_WIRE_EPOCH must be rejected in Focus, FocusGrant, FocusTake, and sleep fence.
        assert!(sa.on_focus_message(FocusState::new(b, MAX_WIRE_EPOCH), |_| true).is_empty());
        assert_eq!(sa.focus().epoch, 1);

        assert!(sa
            .on_focus_grant_at(FocusState::new(a, MAX_WIRE_EPOCH), 1, 10.0, 10.0, 10)
            .is_empty());
        assert_eq!(sa.focus().epoch, 1);

        sa.observe_sleep_fence(MAX_WIRE_EPOCH);
        let _ = sa.on_emergency_release();
        assert!(
            sa.focus().epoch < MAX_WIRE_EPOCH,
            "poisoned sleep fence at MAX_WIRE_EPOCH must not push next_epoch to/past ceiling"
        );
        let base_epoch = sa.focus().epoch;

        // Unreasonably huge jump (e.g. +200_000_000) must be rejected.
        assert!(sa
            .on_focus_message(FocusState::new(b, base_epoch + 200_000_000), |_| true)
            .is_empty());
        assert_eq!(sa.focus().epoch, base_epoch);

        // Legitimate catch-up after weeks offline (e.g. +5_000_000) must still be accepted.
        let _ = sa.on_focus_message(FocusState::new(b, base_epoch + 5_000_000), |_| true);
        assert_eq!(sa.focus().epoch, base_epoch + 5_000_000);
    }

    fn motion(epoch: u64, seq: u64, cum_dx: f64, cum_dy: f64) -> Motion {
        Motion {
            epoch,
            seq,
            cum_dx,
            cum_dy,
        }
    }

    #[test]
    fn handoff_carries_only_the_drivers_leftover_travel_for_the_epoch_given_away() {
        let (driver, other) = (h(1), h(3));
        let mut rx = ReceiverTracker::new();

        // Focus host at epoch 4: the driver's motion is applied as usual.
        assert_eq!(rx.apply_motion(driver, motion(4, 1, -30.0, 0.0), 4), Some((-30.0, 0.0)));
        // No hand-off yet: a stale sample is not carried anywhere.
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 2, -40.0, 0.0), 5, 100), None);

        // The move above crossed the edge: focus was handed on at epoch 5.
        rx.begin_handoff(4, 5, 100);
        // The driver has not heard yet and keeps sending for epoch 4: only the new part is carried.
        assert_eq!(
            rx.carry_handoff_motion(driver, motion(4, 3, -55.0, 4.0), 5, 110),
            Some((-25.0, 4.0))
        );
        // Duplicates, reordered samples and samples without movement carry nothing.
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 3, -55.0, 4.0), 5, 111), None);
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 2, -40.0, 0.0), 5, 112), None);
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 4, -55.0, 4.0), 5, 113), None);
        // Another epoch, or a peer whose motion was never tracked for epoch 4, is never carried:
        // its first sample would otherwise count as one huge jump from zero.
        assert_eq!(rx.carry_handoff_motion(driver, motion(5, 1, 9.0, 9.0), 5, 114), None);
        assert_eq!(rx.carry_handoff_motion(driver, motion(3, 9, 9.0, 9.0), 5, 114), None);
        assert_eq!(rx.carry_handoff_motion(other, motion(4, 1, 500.0, 500.0), 5, 115), None);
        assert_eq!(
            rx.carry_handoff_motion(driver, motion(4, 5, f64::NAN, 0.0), 5, 116),
            None
        );
        // Pruning for the epoch that was handed to keeps the carried cursor alive.
        rx.prune_old_motion(5);
        assert_eq!(
            rx.carry_handoff_motion(driver, motion(4, 6, -60.0, 4.0), 5, 120),
            Some((-5.0, 0.0))
        );
    }

    #[test]
    fn blocked_remainder_is_what_the_edge_cut_off_and_never_more_than_the_move() {
        // 5 units were left to the left edge, the move asked for 50: 45 remain.
        assert_eq!(
            blocked_remainder((2, 5.0, 300.0), (2, 0.0, 300.0), -50.0, 3.0, Edge::Left),
            (-45.0, 0.0)
        );
        assert_eq!(
            blocked_remainder((2, 790.0, 10.0), (2, 799.0, 14.0), 20.0, 4.0, Edge::Right),
            (11.0, 0.0)
        );
        assert_eq!(
            blocked_remainder((2, 10.0, 590.0), (2, 12.0, 599.0), 2.0, 30.0, Edge::Bottom),
            (0.0, 21.0)
        );
        // Already resting on the edge: the whole push remains.
        assert_eq!(
            blocked_remainder((2, 0.0, 300.0), (2, 0.0, 300.0), -8.0, 0.0, Edge::Left),
            (-8.0, 0.0)
        );
        // A stale start position can never produce more than the move or reverse it.
        assert_eq!(
            blocked_remainder((2, 700.0, 300.0), (2, 0.0, 300.0), -50.0, 0.0, Edge::Left),
            (0.0, 0.0)
        );
        assert_eq!(
            blocked_remainder((2, 0.0, 300.0), (2, 400.0, 300.0), -50.0, 0.0, Edge::Left),
            (-50.0, 0.0)
        );
        // The move went through another display of the same computer: nothing is guessed.
        assert_eq!(
            blocked_remainder((1, 5.0, 300.0), (2, 0.0, 300.0), -50.0, 0.0, Edge::Left),
            (0.0, 0.0)
        );
        assert_eq!(
            blocked_remainder((2, 5.0, 300.0), (2, 0.0, 300.0), f64::NAN, 0.0, Edge::Left),
            (0.0, 0.0)
        );
    }

    #[test]
    fn handoff_carry_ends_with_the_window_or_the_next_focus_change() {
        let driver = h(1);

        // The window runs out: a driver that never hears of the hand-off is cut off.
        let mut rx = ReceiverTracker::new();
        assert!(rx.apply_motion(driver, motion(4, 1, -30.0, 0.0), 4).is_some());
        rx.begin_handoff(4, 5, 100);
        let late = 100 + HANDOFF_CARRY_WINDOW_MS + 1;
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 2, -40.0, 0.0), 5, late), None);
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 3, -50.0, 0.0), 5, 110), None);

        // Focus moved on again (epoch 6): nothing more is carried, also after returning to 5.
        let mut rx = ReceiverTracker::new();
        assert!(rx.apply_motion(driver, motion(4, 1, -30.0, 0.0), 4).is_some());
        rx.begin_handoff(4, 5, 100);
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 2, -40.0, 0.0), 6, 110), None);
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 3, -50.0, 0.0), 5, 111), None);

        // A newer focus epoch prunes the old cursor and the hand-off with it.
        let mut rx = ReceiverTracker::new();
        assert!(rx.apply_motion(driver, motion(4, 1, -30.0, 0.0), 4).is_some());
        rx.begin_handoff(4, 5, 100);
        rx.prune_old_motion(7);
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 2, -40.0, 0.0), 5, 110), None);
    }

    #[test]
    fn carried_travel_joins_this_hosts_own_motion_stream_over_tcp() {
        let (a, b, c) = (h(1), h(2), h(3));
        let mut sb = FocusSession::new(b, Os::Windows);

        // B holds the cursor: there is nowhere to carry to.
        assert!(sb.carry_handoff_motion(c, -5.0, 0.0).is_empty());

        // B handed the cursor to A at epoch 7 and is grabbed, with Combine devices on.
        let _ = sb.on_focus_message(FocusState::new(a, 7), |_| true);
        assert!(!sb.is_focus());
        assert!(sb.carry_handoff_motion(c, 0.0, 0.0).is_empty());
        assert!(sb.carry_handoff_motion(c, f64::INFINITY, 0.0).is_empty());
        assert_eq!(
            sb.carry_handoff_motion(c, -25.0, 4.0),
            vec![FocusAction::SendTcp {
                to: a,
                message: Message::Motion(motion(7, 1, -25.0, 4.0)),
            }]
        );
        assert_eq!(
            sb.carry_handoff_motion(a, -5.0, 0.0),
            vec![FocusAction::SendTcp {
                to: a,
                message: Message::Motion(motion(7, 2, -30.0, 4.0)),
            }]
        );

        // With Combine devices off this host's devices may not act on A, so a third computer's
        // travel is not carried. A's own travel still goes back to A.
        sb.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        assert!(sb.carry_handoff_motion(c, -5.0, 0.0).is_empty());
        assert_eq!(
            sb.carry_handoff_motion(a, -5.0, 1.0),
            vec![FocusAction::SendTcp {
                to: a,
                message: Message::Motion(motion(7, 3, -35.0, 5.0)),
            }]
        );
    }

    #[test]
    fn with_combine_devices_off_the_drivers_travel_follows_the_cursor_to_a_third_computer() {
        let (a, b, c, d) = (h(1), h(2), h(3), h(4));
        // B held the cursor that C drives and has handed it on to A.
        let mut sb = FocusSession::new(b, Os::Windows);
        sb.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        let _ = sb.on_focus_message(FocusState { host: a, driver: c, epoch: 7 }, |_| true);
        // What C sent before it heard of the hand-off goes on to A: 0.8.5 dropped it here.
        assert_eq!(
            sb.carry_handoff_motion(c, -25.0, 4.0),
            vec![FocusAction::SendTcp {
                to: a,
                message: Message::Motion(motion(7, 1, -25.0, 4.0)),
            }]
        );
        // A computer that neither holds nor drives the cursor still has no say.
        assert!(sb.carry_handoff_motion(d, -5.0, 0.0).is_empty());
    }

    #[test]
    fn the_platform_beacon_is_a_motion_that_every_receiver_ignores() {
        let peer = h(1);
        assert_eq!(platform_beacon(Platform::Windows), None);
        assert_eq!(platform_beacon(Platform::MacOs), None);
        let beacon = platform_beacon(Platform::Linux).expect("Linux announces itself");
        assert_eq!(platform_from_beacon(&beacon), Some(Platform::Linux));
        // Neither beacon is taken for the other, and ordinary motion is neither.
        assert!(!is_handoff_echo_beacon(&beacon));
        assert_eq!(platform_from_beacon(&handoff_echo_beacon()), None);
        assert_eq!(platform_from_beacon(&motion(0, 1, 2.0, 1.0)), None);
        assert_eq!(platform_from_beacon(&motion(1, 0, 2.0, 1.0)), None);
        assert_eq!(platform_from_beacon(&motion(0, 0, 2.0, 7.0)), None, "an unknown platform code");
        // What 0.8.5 and older do with it, as focus host and while handing on: nothing. Their
        // receiver is this one (`apply_motion` and `carry_handoff_motion` refuse sequence zero).
        for epoch in [0, 1, 4] {
            let mut rx = ReceiverTracker::new();
            assert_eq!(rx.apply_motion(peer, beacon, epoch), None);
            assert_eq!(rx.apply_motion(peer, motion(epoch, 1, -30.0, 0.0), epoch), Some((-30.0, 0.0)));
            assert_eq!(rx.apply_motion(peer, beacon, epoch), None);
            assert_eq!(rx.apply_motion(peer, motion(epoch, 2, -40.0, 0.0), epoch), Some((-10.0, 0.0)));
            rx.begin_handoff(epoch, epoch + 1, 100);
            assert_eq!(rx.carry_handoff_motion(peer, beacon, epoch + 1, 110), None);
        }
    }

    #[test]
    fn the_echo_beacon_is_a_motion_that_every_receiver_ignores() {
        let peer = h(1);
        let beacon = handoff_echo_beacon();
        assert!(is_handoff_echo_beacon(&beacon));
        assert!(!is_handoff_echo_beacon(&motion(0, 1, 1.0, 0.0)));
        assert!(!is_handoff_echo_beacon(&motion(1, 0, 1.0, 0.0)));
        // What 0.8.5 does with it, as focus host and while handing on: nothing.
        for epoch in [0, 1, 4] {
            let mut rx = ReceiverTracker::new();
            assert_eq!(rx.apply_motion(peer, beacon, epoch), None);
            assert_eq!(rx.apply_motion(peer, motion(epoch, 1, -30.0, 0.0), epoch), Some((-30.0, 0.0)));
            assert_eq!(rx.apply_motion(peer, beacon, epoch), None);
            rx.begin_handoff(epoch, epoch + 1, 100);
            assert_eq!(rx.carry_handoff_motion(peer, beacon, epoch + 1, 110), None);
            // The stream goes on where it was.
            assert_eq!(
                rx.carry_handoff_motion(peer, motion(epoch, 2, -40.0, 0.0), epoch + 1, 111),
                Some((-10.0, 0.0))
            );
        }
    }

    #[test]
    fn the_host_that_hands_the_cursor_home_echoes_the_stream_and_stops_carrying_it() {
        let (driver, other) = (h(1), h(3));
        let mut rx = ReceiverTracker::new();
        // Nothing to echo without a hand-off or without a tracked stream.
        assert_eq!(rx.echo_handoff(driver), None);
        assert!(rx.apply_motion(driver, motion(4, 1, -30.0, 0.0), 4).is_some());
        assert!(rx.apply_motion(driver, motion(4, 2, -40.0, 2.0), 4).is_some());
        assert!(rx.apply_motion(other, motion(4, 1, 10.0, 0.0), 4).is_some());
        assert_eq!(rx.echo_handoff(driver), None);
        rx.begin_handoff(4, 5, 100);
        assert_eq!(rx.echo_handoff(h(9)), None);

        assert_eq!(rx.echo_handoff(driver), Some(motion(4, 2, -40.0, 2.0)));
        // The driver applies the rest of its stream itself: carrying it too would double it.
        assert_eq!(rx.carry_handoff_motion(driver, motion(4, 3, -55.0, 4.0), 5, 110), None);
        // Another computer's stream is carried as before.
        assert_eq!(
            rx.carry_handoff_motion(other, motion(4, 2, 15.0, 0.0), 5, 111),
            Some((5.0, 0.0))
        );
    }

    /// B drives the cursor on A (epoch 7) and has sent two samples when A hands it home.
    fn driver_that_gets_its_cursor_back() -> (FocusSession, HostId, HostId) {
        let (a, b) = (h(1), h(2));
        let mut sb = FocusSession::new(b, Os::Windows);
        let _ = sb.on_focus_message(FocusState::new(a, 7), |_| true);
        assert_eq!(sb.carry_handoff_motion(a, -25.0, 4.0).len(), 1);
        assert_eq!(sb.carry_handoff_motion(a, -5.0, 0.0).len(), 1);
        (sb, a, b)
    }

    #[test]
    fn turns_before_rejoining_the_same_epoch_cannot_clear_the_entry_guard() {
        let (a, b) = (h(1), h(2));
        let layout = Layout::new(1, a, vec![p(a, 1, 0, 0, 800, 600), p(b, 2, 800, 0, 800, 600)]);
        let mut s = FocusSession::new(b, Os::MacOs);
        let drive = |s: &mut FocusSession, reports: &[f64]| {
            s.enter_space_as_joiner();
            s.on_focus_message(FocusState { host: a, driver: b, epoch: 7 }, |_| true);
            for &dx in reports {
                assert!(s.on_local_move(&layout, None, 0.0, 0.0, dx, 0.0, |_| true).0);
            }
        };
        drive(&mut s, &[1.0, 40.0, -10.0]);
        s.leave_space();
        // Same peer and sequence numbers, but this time there was no inward excursion.
        drive(&mut s, &[-1.0, -20.0, -10.0]);
        s.on_focus_grant_at(FocusState { host: b, driver: b, epoch: 8 }, 2, 0.0, 300.0, 100);
        assert_eq!(s.take_echoed_travel(a, motion(7, 1, -1.0, 0.0), 101), Some((-30.0, 0.0)));
        assert!(s.on_injected_move_blocked_at(b, &layout, 2, 0.0, 300.0, Edge::Left, 101, |_| true).is_empty());
    }

    #[test]
    fn a_delayed_echo_can_span_two_displays_in_one_step() {
        let (mut sb, a, b) = driver_that_gets_its_cursor_back();
        // A has played the first two reports. Another 50 are still in flight.
        for _ in 0..50 {
            sb.carry_handoff_motion(a, 80.0, 0.0);
        }
        let home = FocusState { host: b, driver: b, epoch: 8 };
        sb.on_focus_grant_at(home, 2, 0.0, 720.0, 100);
        let travel = sb.take_echoed_travel(a, motion(7, 2, -30.0, 4.0), 100).unwrap();
        assert_eq!(travel, (4000.0, 0.0));
        let start = (2, 0.0, 720.0);
        let end = (12, 1079.0, 980.0);
        let display = |id, local_x, local_y, width, height| seam_proto::DisplayInfo {
            id, name: String::new(), local_x, local_y, width, height, scale: 1.0, primary: id == 2,
        };
        let displays = [display(2, 0, 0, 2560, 1440), display(12, 2560, -260, 1080, 1920)];
        assert_eq!(injected_remainder(&displays, start, end, travel.0, travel.1, Edge::Right), (361.0, 0.0));
        assert_eq!(injected_remainder(&displays, end, start, -4000.0, 0.0, Edge::Left), (-361.0, 0.0));
        assert_eq!(injected_remainder(&displays, end, start, 4000.0, 0.0, Edge::Right), (0.0, 0.0));
        assert_eq!(injected_remainder(&[], start, end, 4000.0, 0.0, Edge::Right), (0.0, 0.0));
    }

    #[test]
    fn the_driver_applies_itself_what_the_echo_says_never_arrived() {
        let (mut sb, a, b) = driver_that_gets_its_cursor_back();
        let home = FocusState { host: b, driver: b, epoch: 8 };
        assert!(!sb.on_focus_grant_at(home, 2, 0.0, 100.0, 50).is_empty());
        // Not an echo of the stream that was left: another sender, another epoch, or more
        // than was ever sent.
        assert_eq!(sb.take_echoed_travel(h(3), motion(7, 1, -25.0, 4.0), 60), None);
        assert_eq!(sb.take_echoed_travel(a, motion(6, 1, -25.0, 4.0), 60), None);
        assert_eq!(sb.take_echoed_travel(a, motion(7, 3, -25.0, 4.0), 60), None);
        assert_eq!(sb.take_echoed_travel(a, motion(7, 1, f64::NAN, 4.0), 60), None);
        // A applied the first sample: the second one is applied here, once.
        assert_eq!(sb.take_echoed_travel(a, motion(7, 1, -25.0, 4.0), 60), Some((-5.0, 0.0)));
        assert_eq!(sb.take_echoed_travel(a, motion(7, 1, -25.0, 4.0), 60), None);

        // Everything arrived: nothing to apply.
        let (mut sb, a, b) = driver_that_gets_its_cursor_back();
        let _ = sb.on_focus_grant_at(FocusState { host: b, driver: b, epoch: 8 }, 2, 0.0, 100.0, 50);
        assert_eq!(sb.take_echoed_travel(a, motion(7, 2, -30.0, 4.0), 60), None);

        // Switched off, the echo is not used and the travel comes back the old way.
        let (mut sb, a, b) = driver_that_gets_its_cursor_back();
        sb.set_handoff_echo(false);
        let _ = sb.on_focus_grant_at(FocusState { host: b, driver: b, epoch: 8 }, 2, 0.0, 100.0, 50);
        assert_eq!(sb.take_echoed_travel(a, motion(7, 1, -25.0, 4.0), 60), None);
    }

    /// SEAM-09-06.
    #[test]
    fn an_echo_is_taken_only_shortly_after_the_grant() {
        let window = 2 * HANDOFF_CARRY_WINDOW_MS;
        let home = |sb: &mut FocusSession, b| {
            assert!(!sb.on_focus_grant_at(FocusState { host: b, driver: b, epoch: 8 }, 2, 0.0, 100.0, 50).is_empty());
        };
        // At the end of the window the echo still counts.
        let (mut sb, a, b) = driver_that_gets_its_cursor_back();
        home(&mut sb, b);
        assert_eq!(sb.take_echoed_travel(a, motion(7, 1, -25.0, 4.0), 50 + window), Some((-5.0, 0.0)));

        // After it, the host that once held the cursor can no longer move this one's cursor by
        // naming an amount, however long it waits, and not by trying again either.
        let (mut sb, a, b) = driver_that_gets_its_cursor_back();
        home(&mut sb, b);
        assert_eq!(sb.take_echoed_travel(a, motion(7, 1, 9_000.0, 9_000.0), 51 + window), None);
        assert_eq!(sb.take_echoed_travel(a, motion(7, 1, 9_000.0, 9_000.0), 60), None);
    }

    #[test]
    fn an_echo_that_overtakes_its_grant_waits_for_it() {
        let (mut sb, a, _) = driver_that_gets_its_cursor_back();
        assert!(!sb.hold_early_echo(h(3), motion(7, 1, -25.0, 4.0)), "not the focus host");
        assert!(!sb.hold_early_echo(a, motion(6, 1, -25.0, 4.0)), "not this epoch");
        assert!(!sb.hold_early_echo(a, handoff_echo_beacon()));
        assert!(sb.hold_early_echo(a, motion(7, 1, -25.0, 4.0)));
        assert_eq!(sb.take_early_echo(), Some((a, motion(7, 1, -25.0, 4.0))));
        assert_eq!(sb.take_early_echo(), None);

        // Only peers that sent the beacon are sent an echo.
        assert!(!sb.echoes_handoff_to(a));
        sb.note_echo_peer(a);
        assert!(sb.echoes_handoff_to(a));
        sb.forget_echo_peer(a);
        assert!(!sb.echoes_handoff_to(a));
        sb.note_echo_peer(a);
        sb.set_handoff_echo(false);
        assert!(!sb.echoes_handoff_to(a));
    }

    #[test]
    fn a_local_crossing_sends_on_what_the_border_cut_off_the_crossing_move() {
        let (a, b) = (h(1), h(2));
        let layout = Layout::new(1, a, vec![p(a, 1, 0, 0, 800, 600), p(b, 2, 800, 0, 800, 600)]);
        let mut sa = FocusSession::new(a, Os::MacOs);
        let _ = sa.enter_space_as_creator();

        // 790 -> 799 uses 9 of the 30 units. The other 21 follow the grant over TCP, as the
        // first sample of A's motion for the new epoch.
        assert_eq!(sa.on_local_move_at(&layout, Some(1), 790.0, 300.0, 5.0, 0.0, 10, |_| true).1, vec![]);
        let (suppress, actions) =
            sa.on_local_move_at(&layout, Some(1), 799.0, 303.0, 30.0, 3.0, 20, |_| true);
        assert!(suppress);
        let sends: Vec<&Message> = actions
            .iter()
            .filter_map(|action| match action {
                FocusAction::SendTcp { to, message } if *to == b => Some(message),
                _ => None,
            })
            .collect();
        assert!(matches!(sends[0], Message::FocusGrant { epoch: 2, x, y, .. } if *x == 0.0 && *y == 303.0));
        assert_eq!(sends[1], &Message::Motion(motion(2, 1, 21.0, 0.0)));
        assert_eq!(sends.len(), 2);

        // The next move continues the same stream.
        let (_, actions) = sa.on_local_move_at(&layout, None, 0.0, 0.0, 4.0, 1.0, 30, |_| true);
        assert_eq!(
            actions,
            vec![FocusAction::SendMotion { to: b, motion: motion(2, 2, 25.0, 1.0) }]
        );

        // A move that ends exactly on the border and one whose start is unknown carry nothing,
        // and a stale start never carries more than the move itself.
        for (start_x, x, dx, rest) in [(789.0, 799.0, 10.0, None), (100.0, 799.0, 10.0, None), (799.0, 799.0, 6.0, Some(6.0)), (900.0, 799.0, 6.0, Some(6.0))] {
            let mut sa = FocusSession::new(a, Os::MacOs);
            let _ = sa.enter_space_as_creator();
            sa.set_last_local_cursor(1, start_x, 300.0);
            let (_, actions) = sa.on_local_move_at(&layout, Some(1), x, 300.0, dx, 0.0, 20, |_| true);
            let carried = actions.iter().find_map(|action| match action {
                FocusAction::SendTcp { message: Message::Motion(m), .. } => Some(m.cum_dx),
                _ => None,
            });
            assert_eq!(carried, rest, "start {start_x}, move {dx}");
        }
    }

    #[test]
    fn the_host_that_granted_the_cursor_may_return_travel_in_separate_device_mode() {
        let (a, b, c) = (h(1), h(2), h(3));
        let mut sa = FocusSession::new(a, Os::MacOs);
        sa.set_options(false, ModifierLayout::Positional, DEFAULT_CORNER_DEADZONE);
        let _ = sa.on_focus_message(FocusState { host: b, driver: a, epoch: 4 }, |_| true);
        assert!(!sa.accepts_handoff_motion(b, 0));

        // B hands the cursor back to A, its driver.
        assert!(!sa.on_focus_grant_at(FocusState { host: a, driver: a, epoch: 5 }, 1, 799.0, 300.0, 100).is_empty());
        sa.note_grant_sender(b, 100);
        assert!(!sa.accepts_remote_input(b));
        assert!(sa.accepts_handoff_motion(b, 100));
        assert!(sa.accepts_handoff_motion(b, 100 + 2 * HANDOFF_CARRY_WINDOW_MS));
        assert!(!sa.accepts_handoff_motion(b, 101 + 2 * HANDOFF_CARRY_WINDOW_MS));
        assert!(!sa.accepts_handoff_motion(c, 100));

        // The permission ends with the epoch.
        let layout = Layout::new(1, a, vec![p(a, 1, 0, 0, 800, 600), p(b, 2, 800, 0, 800, 600)]);
        let (crossed, _) = sa.on_local_move_at(&layout, Some(1), 799.0, 300.0, 5.0, 0.0, 400, |_| true);
        assert!(crossed);
        assert!(!sa.accepts_handoff_motion(b, 400));
        assert!(!sa.on_focus_grant_at(FocusState { host: a, driver: a, epoch: 7 }, 1, 799.0, 300.0, 500).is_empty());
        assert!(!sa.accepts_handoff_motion(b, 500));
    }


    /// Travel of this host's own device that comes home is told apart from the motion of the
    /// computer it comes through (the pointer speed applies to the second only).
    #[test]
    fn own_travel_that_comes_home_is_told_apart_from_the_granters_own_motion() {
        let (a, b, c) = (h(1), h(2), h(3));
        let grant = |driver, epoch| FocusState { host: a, driver, epoch };
        // A's device is moving the cursor on `on` at 100 ms.
        let moving = |on: &[HostId], echo: bool| {
            let mut sa = FocusSession::new(a, Os::MacOs);
            if echo {
                sa.note_echo_peer(b);
            }
            for (i, host) in on.iter().enumerate() {
                let epoch = 4 + i as u64;
                let _ = sa.on_focus_message(FocusState { host: *host, driver: a, epoch }, |_| true);
                let layout = Layout::new(1, a, vec![p(a, 1, 0, 0, 800, 600)]);
                let (taken, sent) = sa.on_local_move_at(&layout, Some(1), 400.0, 300.0, -9.0, 0.0, 100, |_| true);
                assert!(taken && !sent.is_empty());
            }
            sa
        };
        let home = |sa: &mut FocusSession, driver, epoch, now_ms| {
            assert!(!sa.on_focus_grant_at(grant(driver, epoch), 1, 799.0, 300.0, now_ms).is_empty());
            sa.note_grant_sender(b, now_ms);
        };
        let echo = |epoch| Motion { epoch, seq: 1, cum_dx: -9.0, cum_dy: 0.0 };

        // One border, B has the echo: until the echo, and never for another computer.
        let mut sa = moving(&[b], true);
        assert!(!sa.returns_own_travel(b, 100), "the cursor is still on B");
        home(&mut sa, a, 5, 120);
        assert!(sa.returns_own_travel(b, 121) && !sa.returns_own_travel(c, 121));
        assert_eq!(sa.take_echoed_travel(b, echo(4), 122), None);
        assert!(!sa.returns_own_travel(b, 122), "from here on it is B's own mouse");
        assert!(sa.returns_own_travel(a, 122), "what an echo gave back");

        // The stream that comes home was a third computer's: A had only passed it on.
        let mut sa = moving(&[], true);
        let _ = sa.on_focus_message(FocusState { host: b, driver: c, epoch: 4 }, |_| true);
        assert!(!sa.carry_handoff_motion(c, -9.0, 0.0).is_empty());
        home(&mut sa, a, 5, 120);
        assert!(!sa.returns_own_travel(b, 121) && !sa.returns_own_travel(a, 121));

        // B is of 0.8.5: for the time in which it returns late motion.
        let mut sa = moving(&[b], false);
        home(&mut sa, a, 5, 120);
        assert!(sa.returns_own_travel(b, 120 + HANDOFF_CARRY_WINDOW_MS));
        assert!(!sa.returns_own_travel(b, 121 + HANDOFF_CARRY_WINDOW_MS));

        // From C over B: what C still had comes through B, after the echo too.
        let mut sa = moving(&[c, b], true);
        home(&mut sa, a, 6, 120);
        let _ = sa.take_echoed_travel(b, echo(5), 122);
        assert!(sa.returns_own_travel(b, 150));
        assert!(!sa.returns_own_travel(b, 121 + HANDOFF_CARRY_WINDOW_MS));

        // The same, so fast that A never heard of B and C's carried motion pushed it home.
        let mut sa = moving(&[c], true);
        home(&mut sa, c, 6, 120);
        assert!(sa.returns_own_travel(b, 150));

        // B's own mouse brought the cursor here, and a hand on C while A's rested.
        let mut sa = moving(&[b], true);
        home(&mut sa, b, 5, 120);
        assert!(!sa.returns_own_travel(b, 121));
        let mut sa = moving(&[b], true);
        home(&mut sa, c, 5, 101 + OWN_HAND_STILL_MS);
        assert!(!sa.returns_own_travel(b, 102 + OWN_HAND_STILL_MS));
    }

    /// The connection matrix: a letter that is down when the link falls silent stays down on
    /// the receiving computer, which repeats it, until the link is declared dead four seconds
    /// later or the stalled stream moves again.
    #[test]
    fn a_silent_control_stream_lets_go_of_the_keys_that_repeat_and_of_nothing_else() {
        let [a, b, c] = [1, 2, 3].map(HostId::from_u128);
        let mut rx = ReceiverTracker::new();
        // Held here for `a`: a letter, Shift and the left button.
        assert_eq!(rx.on_key(a, hid::KEY_A, true, true, b, 0), ReceiverDirective::InjectLocal);
        assert_eq!(rx.on_key(a, hid::KEY_LEFT_SHIFT, true, true, b, 0), ReceiverDirective::InjectLocal);
        assert_eq!(rx.on_button(a, Button::Left, true, true, b, 0), ReceiverDirective::InjectLocal);
        // Held here for `c`, whose stream is fine.
        assert_eq!(rx.on_key(c, hid::KEY_B, true, true, b, 0), ReceiverDirective::InjectLocal);

        let (local, relayed) = rx.on_peer_control_silent(a);
        assert_eq!(local, vec![ReleaseEvent::KeyUp { usage: hid::KEY_A }]);
        assert!(relayed.is_empty());
        // Once per key: nothing is left to let go of.
        assert_eq!(rx.on_peer_control_silent(a), (vec![], vec![]));
        // The release that was stuck in the stream arrives at last and finds nothing held.
        assert_eq!(rx.on_key(a, hid::KEY_A, false, true, b, 0), ReceiverDirective::Ignore);
        // Shift and the button are still held and still end with the link.
        let (local, _) = rx.on_peer_release_or_disconnect(a);
        assert_eq!(
            local,
            vec![
                ReleaseEvent::MouseButtonUp { button: Button::Left },
                ReleaseEvent::KeyUp { usage: hid::KEY_LEFT_SHIFT },
            ]
        );
        assert_eq!(rx.on_key(c, hid::KEY_B, false, true, b, 0), ReceiverDirective::InjectLocal);
    }
    #[test]
    fn motion_for_an_epoch_not_reached_yet_is_held_until_that_epoch_begins() {
        let (driver, other) = (h(1), h(3));
        let mut rx = ReceiverTracker::new();

        // Only motion for a later epoch is held, in order, and never an older sample again.
        assert!(!rx.hold_early_motion(driver, motion(4, 1, 5.0, 0.0), 4, 100));
        assert!(!rx.hold_early_motion(driver, motion(3, 1, 5.0, 0.0), 4, 100));
        assert!(!rx.hold_early_motion(driver, motion(5, 0, 5.0, 0.0), 4, 100));
        assert!(!rx.hold_early_motion(driver, motion(5, 1, f64::NAN, 0.0), 4, 100));
        assert!(!rx.hold_early_motion(driver, motion(MAX_WIRE_EPOCH, 1, 5.0, 0.0), 4, 100));
        assert!(rx.hold_early_motion(driver, motion(5, 2, 12.0, 1.0), 4, 100));
        assert!(!rx.hold_early_motion(driver, motion(5, 1, 5.0, 0.0), 4, 101));
        assert!(rx.hold_early_motion(driver, motion(5, 3, 20.0, 1.0), 4, 102));
        assert!(rx.hold_early_motion(other, motion(6, 1, 9.0, 9.0), 4, 103));

        // The grant for epoch 5 lands: the samples come out in the order they arrived and are
        // applied through the normal path, so the cursor takes the path the hand took and
        // later samples continue from the last one.
        rx.prune_old_motion(5);
        assert_eq!(
            rx.take_early_motion(5, 110),
            vec![(driver, motion(5, 2, 12.0, 1.0)), (driver, motion(5, 3, 20.0, 1.0))]
        );
        assert_eq!(rx.apply_motion(driver, motion(5, 2, 12.0, 1.0), 5), Some((12.0, 1.0)));
        assert_eq!(rx.apply_motion(driver, motion(5, 3, 20.0, 1.0), 5), Some((8.0, 0.0)));
        assert_eq!(rx.apply_motion(driver, motion(5, 4, 26.0, 1.0), 5), Some((6.0, 0.0)));
        assert_eq!(rx.take_early_motion(5, 111), vec![]);

        // A sample that waited too long, or whose epoch was skipped, is dropped.
        assert!(rx.hold_early_motion(driver, motion(7, 1, 3.0, 0.0), 5, 200));
        assert_eq!(rx.take_early_motion(7, 201 + EARLY_MOTION_WINDOW_MS), vec![]);
        assert_eq!(rx.take_early_motion(6, 300), vec![]);
        assert!(rx.hold_early_motion(driver, motion(8, 1, 3.0, 0.0), 7, 400));
        assert_eq!(rx.take_early_motion(9, 401), vec![]);
        assert_eq!(rx.take_early_motion(8, 402), vec![]);

        // A newer epoch replaces what was held for an older one; the window counts from the
        // newest sample; and beyond the limit the oldest samples go, never the total.
        assert!(rx.hold_early_motion(driver, motion(10, 1, 1.0, 0.0), 9, 500));
        assert!(rx.hold_early_motion(driver, motion(11, 1, 2.0, 0.0), 9, 501));
        assert!(rx.hold_early_motion(driver, motion(11, 2, 4.0, 0.0), 9, 900));
        assert_eq!(rx.take_early_motion(10, 901), vec![]);
        assert_eq!(
            rx.take_early_motion(11, 900 + EARLY_MOTION_WINDOW_MS),
            vec![(driver, motion(11, 1, 2.0, 0.0)), (driver, motion(11, 2, 4.0, 0.0))]
        );
        for seq in 1..=EARLY_MOTION_MAX_SAMPLES as u64 + 10 {
            assert!(rx.hold_early_motion(driver, motion(13, seq, seq as f64, 0.0), 12, 1_000));
        }
        let held = rx.take_early_motion(13, 1_001);
        assert_eq!(held.len(), EARLY_MOTION_MAX_SAMPLES);
        assert_eq!(held[0], (driver, motion(13, 11, 11.0, 0.0)));
        assert_eq!(held.last(), Some(&(driver, motion(13, EARLY_MOTION_MAX_SAMPLES as u64 + 10, 266.0, 0.0))));
    }

    /// The 0.8.3 bounce at its last line of defence: the report after the park warp carries
    /// the warp displacement, and the platform backend has not removed it.
    #[test]
    fn one_report_that_lunges_back_right_after_a_crossing_does_not_walk_the_cursor_home() {
        let a = h(1);
        let b = h(2);
        let layout = Layout::new(1, a, vec![p(a, 1, 0, 0, 800, 600), p(b, 2, 800, 0, 800, 600)]);
        let online = |peer: HostId| peer == b;
        let sent = |actions: &[FocusAction]| {
            actions.iter().rev().find_map(|act| match act {
                FocusAction::SendMotion { motion, .. }
                | FocusAction::SendTcp { message: Message::Motion(motion), .. } => {
                    Some((motion.cum_dx, motion.cum_dy))
                }
                _ => None,
            })
        };
        // A 300-unit report takes the cursor from x = 650 across the right border at 799.
        let cross = |guard: bool| {
            let mut sa = FocusSession::new(a, Os::MacOs);
            let _ = sa.enter_space_as_creator();
            sa.set_reverse_lunge_guard(guard);
            sa.set_last_local_cursor(1, 650.0, 300.0);
            let (suppress, actions) =
                sa.on_local_move_at(&layout, Some(1), 799.0, 300.0, 300.0, 0.0, 1000, online);
            assert!(suppress && sa.is_grabbed());
            assert_eq!(sent(&actions), Some((151.0, 0.0)), "the rest of the crossing move");
            sa
        };
        // Parked at x = 400: the next report is the jump from 799 plus 150 units of hand.
        let lunge = (400.0 - 799.0) + 150.0;

        let mut old = cross(false);
        let (_, actions) = old.on_local_move_at(&layout, None, 400.0, 300.0, lunge, 2.0, 1008, online);
        assert_eq!(sent(&actions), Some((-98.0, 2.0)), "0.8.3: back out through the border");

        let mut sa = cross(true);
        let (suppress, actions) =
            sa.on_local_move_at(&layout, None, 400.0, 300.0, lunge, 2.0, 1008, online);
        assert!(suppress);
        assert_eq!(sent(&actions), Some((151.0, 2.0)), "the way back is cut, the rest stays");
        // Once per crossing: whatever follows is the hand's.
        let (_, actions) = sa.on_local_move_at(&layout, None, 400.0, 300.0, 150.0, 0.0, 1016, online);
        assert_eq!(sent(&actions), Some((301.0, 2.0)));
        let (_, actions) = sa.on_local_move_at(&layout, None, 400.0, 300.0, -400.0, 0.0, 1024, online);
        assert_eq!(sent(&actions), Some((-99.0, 2.0)));

        // A hand that turns round is not touched: a small report, or not the first one.
        let mut sa = cross(true);
        let (_, actions) = sa.on_local_move_at(&layout, None, 400.0, 300.0, -100.0, 0.0, 1008, online);
        assert_eq!(sent(&actions), Some((51.0, 0.0)));
        let mut sa = cross(true);
        let _ = sa.on_local_move_at(&layout, None, 400.0, 300.0, 200.0, 0.0, 1008, online);
        let (_, actions) = sa.on_local_move_at(&layout, None, 400.0, 300.0, -340.0, 0.0, 1016, online);
        assert_eq!(sent(&actions), Some((11.0, 0.0)));
        // Nor anything after the cooldown.
        let mut sa = cross(true);
        let late = 1000 + CROSSING_REVERSE_COOLDOWN_MS + 1;
        let (_, actions) = sa.on_local_move_at(&layout, None, 400.0, 300.0, lunge, 0.0, late, online);
        assert_eq!(sent(&actions), Some((-98.0, 0.0)));
    }

    const CHORD: [u16; 3] = [hid::KEY_LEFT_CONTROL, hid::KEY_LEFT_ALT, hid::KEY_LEFT_SHIFT];

    fn windows(_: HostId) -> Option<Os> {
        Some(Os::Windows)
    }

    /// A joiner whose keyboard goes to computer 2.
    fn forwarding(combine: bool) -> FocusSession {
        let mut s = FocusSession::new(h(1), Os::Windows);
        s.set_options(combine, ModifierLayout::Positional, 4.0);
        let _ = s.enter_space_as_joiner();
        let _ = s.on_focus_message(FocusState::new(h(2), 5), |_| true);
        assert!(s.is_grabbed());
        s
    }

    #[test]
    fn claims_of_the_same_instant_are_ordered_by_their_driver_too() {
        let claim = |driver| FocusState { host: h(3), driver: h(driver), epoch: 4 };
        assert!(focus_precedes(claim(2), claim(1)) && !focus_precedes(claim(1), claim(2)));
        for (first, second) in [(1, 2), (2, 1)] {
            let mut s = FocusSession::new(h(4), Os::Windows);
            let _ = s.enter_space_as_joiner();
            let _ = s.on_focus_message(claim(first), |_| true);
            let _ = s.on_focus_message(claim(second), |_| true);
            assert_eq!(s.focus(), claim(2), "the same end, whichever comes first");
        }
    }

    #[test]
    fn a_claim_heard_but_not_taken_over_is_passed_by_the_user_and_not_by_a_repair() {
        let mut s = FocusSession::new(h(1), Os::Windows);
        let _ = s.enter_space_as_creator();
        let before = s.focus().epoch;
        s.hear_claim(before + 5);
        let _ = s.repair_focus(h(1));
        assert_eq!(s.focus().epoch, before + 1, "a repair must not outbid what others agreed on");
        let _ = s.jump_to(Target { host: h(2), display_id: 1, x: 5.0, y: 5.0 }, |_| true);
        assert_eq!(s.focus().epoch, before + 6);
        s.hear_claim(MAX_WIRE_EPOCH);
        let _ = s.on_emergency_release();
        assert!(s.focus().epoch < before + 10, "a claim no computer can make must not count");
    }

    #[test]
    fn the_emergency_release_works_again_while_its_modifiers_stay_down() {
        let mut s = forwarding(true);
        for usage in CHORD {
            let _ = s.on_local_key_at(usage, true, 10, windows);
        }
        assert!(s.on_local_key_at(hid::KEY_ESCAPE, true, 20, windows).0);
        assert!(!s.is_grabbed());
        let _ = s.on_local_key_at(hid::KEY_ESCAPE, false, 30, windows);

        let _ = s.jump_to(Target { host: h(2), display_id: 1, x: 5.0, y: 5.0 }, |_| true);
        assert!(s.is_grabbed());
        let (swallowed, _) = s.on_local_key_at(hid::KEY_ESCAPE, true, 900, windows);
        assert!(swallowed && !s.is_grabbed() && s.is_focus());
    }

    #[test]
    fn the_emergency_release_types_no_escape_and_is_said_once_however_long_it_is_held() {
        for combine in [true, false] {
            for by_hook in [true, false] {
                let mut s = forwarding(combine);
                for usage in CHORD {
                    assert!(s.on_local_key_at(usage, true, 10, windows).0);
                }
                if by_hook {
                    // Windows and macOS find the chord themselves while the devices are away.
                    let _ = s.on_emergency_release();
                } else {
                    assert!(s.on_local_key_at(hid::KEY_ESCAPE, true, 20, windows).0);
                }
                assert!(!s.is_grabbed());
                let epoch = s.focus().epoch;
                for repeat in 0..20 {
                    let (swallowed, actions) = s.on_local_key_at(hid::KEY_ESCAPE, true, 520 + repeat * 30, windows);
                    assert!(swallowed, "the repeated Esc is typed here");
                    assert!(actions.is_empty(), "a held chord must not talk to the Space all the time");
                }
                assert_eq!(s.focus().epoch, epoch);
                assert!(s.on_local_key_at(hid::KEY_ESCAPE, false, 1_200, windows).0);
                for usage in CHORD {
                    assert!(s.on_local_key_at(usage, false, 1_210, windows).0, "the system never saw it pressed");
                }
                assert!(!s.on_local_key_at(hid::KEY_ESCAPE, true, 1_300, windows).0, "the next Esc is an ordinary one");
            }
        }
    }

    #[test]
    fn modifiers_whose_release_was_never_seen_do_not_make_every_escape_an_emergency() {
        let mut s = forwarding(true);
        for usage in CHORD {
            let _ = s.on_local_key_at(usage, true, 10, windows);
        }
        let _ = s.on_local_key_at(hid::KEY_ESCAPE, true, 20, windows);
        let _ = s.on_local_key_at(hid::KEY_ESCAPE, false, 30, windows);
        let late = 20 + KEPT_MODIFIER_MS + 1;
        assert!(!s.on_local_key_at(hid::KEY_ESCAPE, true, late, windows).0);
        assert!(!s.on_local_key_at(hid::KEY_ESCAPE, false, late + 10, windows).0);
        // Pressed anew, they count at once.
        for usage in CHORD {
            let _ = s.on_local_key_at(usage, true, late + 20, windows);
        }
        assert!(s.on_local_key_at(hid::KEY_ESCAPE, true, late + 30, windows).0);
    }

    #[test]
    fn a_key_held_by_a_peer_and_by_a_computer_behind_it_is_one_press_here() {
        use ReceiverDirective::{Ignore, InjectLocal};
        let (a, b) = (h(1), h(2));
        for (first, second) in [(0, 1), (1, 0)] {
            let mut rx = ReceiverTracker::new();
            let key = hid::KEY_LEFT_CONTROL;
            assert_eq!(rx.on_key(a, key, true, true, b, first), InjectLocal);
            assert_eq!(rx.on_key(a, key, true, true, b, second), Ignore, "pressed twice");
            assert_eq!(rx.on_key(a, key, false, true, b, first), Ignore, "released while held");
            assert_eq!(rx.on_key(a, key, false, true, b, second), InjectLocal);
            assert_eq!(rx.on_key(a, key, false, true, b, second), Ignore);

            let button = Button::Left;
            assert_eq!(rx.on_button(a, button, true, true, b, first), InjectLocal);
            assert_eq!(rx.on_button(a, button, true, true, b, second), Ignore);
            assert_eq!(rx.on_button(a, button, false, true, b, first), Ignore);
            assert_eq!(rx.on_button(a, button, false, true, b, second), InjectLocal);

            // The same press said twice, then released once: nothing may stay down.
            for hops in [first, second] {
                assert_eq!(rx.on_key(a, key, true, true, b, hops), InjectLocal);
                assert_eq!(rx.on_key(a, key, true, true, b, hops), InjectLocal);
                assert_eq!(rx.on_key(a, key, false, true, b, hops), InjectLocal);
            }
            // A release that finds only the other one's press still releases.
            assert_eq!(rx.on_key(a, key, true, true, b, first), InjectLocal);
            assert_eq!(rx.on_key(a, key, false, true, b, second), InjectLocal);
            // The link's end releases once whatever both held.
            assert_eq!(rx.on_key(a, key, true, true, b, first), InjectLocal);
            assert_eq!(rx.on_key(a, key, true, true, b, second), Ignore);
            assert_eq!(rx.on_peer_release_all(a).0, vec![ReleaseEvent::KeyUp { usage: key }]);
            assert_eq!(rx.on_key(a, key, true, true, b, second), InjectLocal);
            assert_eq!(rx.on_key(a, key, false, true, b, second), InjectLocal);
        }
    }

    #[test]
    fn review2_queued_burst_within_in_flight_ms_cuts_genuine_reversal() {
        let (mac, win) = (h(1), h(2));
        let layout = Layout::new(
            1,
            mac,
            vec![
                Placement { host: mac, display_id: 1, gx: 0, gy: 0, w: 1440, h: 900 },
                Placement { host: win, display_id: 2, gx: 1440, gy: 0, w: 1440, h: 900 },
            ],
        );
        let mut s = FocusSession::new(mac, Os::MacOs);
        let _ = s.enter_space_as_creator();
        s.set_last_local_cursor(1, 1410.0, 450.0);

        let (sup, _) = s.on_local_move_at(&layout, Some(1), 1439.0, 450.0, 60.0, 0.0, 1000, |_| true);
        assert!(sup);
        assert_eq!(s.active_host(), win);

        // Five genuine reports drained back-to-back within 2 ms of handling time after a stall.
        let mut last_cum_dx = 0.0;
        for dx in [20.0, 10.0, -20.0, -60.0] {
            let (_, acts) = s.on_local_move_at(&layout, Some(1), 720.0, 450.0, dx, 0.0, 1002, |_| true);
            last_cum_dx = acts.iter().find_map(|a| match a {
                FocusAction::SendMotion { motion, .. } => Some(motion.cum_dx),
                _ => None,
            }).unwrap();
        }
        // Fifth report: genuine reversal (-130) must NOT be zeroed.
        let (_, acts5) = s.on_local_move_at(&layout, Some(1), 720.0, 450.0, -130.0, 0.0, 1002, |_| true);
        let cum_after = acts5.iter().find_map(|a| match a {
            FocusAction::SendMotion { motion, .. } => Some(motion.cum_dx),
            _ => None,
        });
        assert_eq!(
            cum_after,
            Some(last_cum_dx - 130.0),
            "genuine queued reversal (-130) was cut by CROSSING_IN_FLIGHT_MS"
        );
    }

    #[test]
    fn review2_stale_own_crossing_survives_focus_change_and_cuts_unrelated_motion() {
        let (a, b, c) = (h(1), h(2), h(3));
        let layout = Layout::new(
            1,
            a,
            vec![
                Placement { host: a, display_id: 1, gx: 0, gy: 0, w: 1440, h: 900 },
                Placement { host: b, display_id: 2, gx: 1440, gy: 0, w: 1440, h: 900 },
                Placement { host: c, display_id: 3, gx: 2880, gy: 0, w: 1440, h: 900 },
            ],
        );
        let mut s = FocusSession::new(a, Os::MacOs);
        let _ = s.enter_space_as_creator();
        s.set_last_local_cursor(1, 1410.0, 450.0);

        // A crosses Right to B at t=1000.
        let (sup, _) = s.on_local_move_at(&layout, Some(1), 1439.0, 450.0, 60.0, 0.0, 1000, |_| true);
        assert!(sup);
        let epoch_b = s.focus().epoch;

        // B grants focus back to A, then C takes focus (grabbing A without A crossing).
        let _ = s.on_focus_grant_at(FocusState::new(a, epoch_b + 1), 1, 700.0, 450.0, 1010);
        let _ = s.on_focus_message(FocusState::new(c, epoch_b + 2), |_| true);
        assert_eq!(s.active_host(), c);

        // First move on C of -150 is unrelated to the earlier crossing to B and must not be cut.
        let (_, acts) = s.on_local_move_at(&layout, Some(1), 720.0, 450.0, -150.0, 0.0, 1030, |_| true);
        let cum_dx = acts.iter().find_map(|act| match act {
            FocusAction::SendMotion { motion, .. } => Some(motion.cum_dx),
            _ => None,
        });
        assert_eq!(cum_dx, Some(-150.0), "unrelated motion on C was cut by stale own_crossing");
    }
}
