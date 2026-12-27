# Architecture (0.8.6, protocol 8)

How the current code works.


## Map
```
ui/                    index.html, style.css, app.js, arrange.js, audio.js, clipboard.js, connection.js and others (no bundler)
app/src-tauri/         Tauri shell: tray, window, autostart. bridge.rs exposes Engine as commands and the `snapshot` event
crates/seam-daemon/    Engine: glues everything together. Also the headless `seam-cli`
crates/seam-core/      Pure logic: layout geometry, edge crossing, focus state machine, availability. No OS, no async
crates/seam-proto/     Wire messages, framing, HID key maps
crates/seam-net/       Discovery, membership, encrypted TCP, UDP lanes, bulk lane, link statistics
crates/seam-platform/  Displays / Capture / Inject traits with Windows, macOS and Linux backends
packaging/linux/       udev rule (shipped switched off), the script that switches it, the pre-removal script of the Linux packages
crates/seam-clipboard/ Clipboard backends, formats, lazy file promises, safe file names
crates/seam-audio/     Capture, Opus, jitter buffer, mixer, playback, and the simulated latency bench
```
Dependencies point downwards: app → daemon → net / platform / clipboard / audio / core → proto.

| To change | Start in |
|---|---|
| Who owns the cursor, crossing rules | `seam-core/src/focus.rs`, then `seam-daemon/src/engine.rs` |
| Shortcuts across a Mac and a PC | `seam-core/src/shortcuts.rs` and `shortcuts/table.rs`, then `seam-daemon/src/engine/shortcuts.rs`; UI in `ui/shortcuts.js` |
| Speed and direction of another computer's mouse | `seam-core/src/feel.rs`, `seam-daemon/src/engine/feel.rs`; UI in `ui/feel.js` |
| Sleep, lock, wake | `seam-core/src/availability.rs`, `seam-daemon/src/engine/availability.rs`, `seam-platform/src/{windows.rs,macos/power.rs}` |
| Monitor geometry, snapping | `seam-core/src/layout.rs`. Remembered layouts: `layout/topology.rs`, `engine/profiles.rs` |
| Hooks and cursor hiding | `seam-platform/src/{windows,macos}/capture.rs`, `windows/cursor.rs` |
| Pointer drawn by Seam on a computer without a mouse | `seam-platform/src/windows/overlay.rs`, `sync_pointer_overlay` in `seam-daemon/src/engine.rs` |
| The glow and the messages on the screen (focus cue) | `seam-core/src/cue.rs` and `cue/paint.rs`, `seam-daemon/src/engine/focus_cue.rs`, `seam-platform/src/{windows,macos}/cue.rs` |
| Injection | `seam-platform/src/{windows,macos}/inject.rs` |
| Anything on Linux | [Linux](#linux) below; `seam-platform/src/linux/`, `seam-clipboard/src/x11.rs`, `seam-audio/src/{capture_linux.rs,playback/linux.rs}` |
| Motion pacing, replay protection | `seam-net/src/udp.rs` |
| How late or bunched motion is applied on the controlled computer | `seam-daemon/src/engine/motion_replay.rs`, `inject_thread_loop` in `engine.rs` |
| Connecting, heartbeat, reconnect | `seam-net/src/node.rs`, `discovery.rs` |
| Security and joining | `seam-net/src/{membership,secret,transport}.rs`, `seam-daemon/src/space.rs` |
| Clipboard and files | `seam-daemon/src/clipboard.rs`, `clipboard/file_offer.rs`, `seam-net/src/bulk.rs` |
| Clipboard history | `seam-clipboard/src/history.rs` (rules) and `marks.rs` (private marks), `seam-daemon/src/clipboard/history.rs` (when), `engine/clipboard_history.rs`; UI in `ui/clipboard.js` |
| Audio | `seam-daemon/src/audio.rs`, `seam-audio/src/{capture,deadlines,jitter,mixer,playback}.rs` |
| Why a link is unsteady, the popover hint | `seam-daemon/src/{link_diagnostics,awdl}.rs`, `openPop` in `ui/connection.js` |

## Coordinates
Everything between crates uses logical units: DIP on Windows, Quartz points on macOS, origin at the primary display.
The `Layout` places every display, keyed by `(host_id, display_id)`, on one integer canvas. Crossings map 1:1 in those units.
By default a host's displays move as one block (`lock_arrangement`). When unlocked, Apply also rewrites that computer's OS arrangement.
Saved layouts are kept per set of connected displays, so plugging or unplugging one restores the layout last applied for that set.

## Focus: one cursor in the Space
- `FocusState` has a **focus host** (where the cursor is), a **driver** (whose pointing device brought it there) and an epoch.
- The focus host decides crossings, from its real cursor position. Other hosts hide and hold their own cursor ("grab") and forward input.
  What a host sends is decided under the engine's lock and sent after it, so two threads can send in the other order. A press whose
  release was decided in between gets that release once more behind it (`FocusSession::release_overtaken`).
- `FocusGrant` hands focus over with exact entry coordinates. `Focus` replicates it. `FocusTake` asks for it back. `ReleaseAll` lifts held input.
  Higher epoch wins, with the host ID and then the driver ID as tie-break, so any two claims have one winner everywhere.
- **All computers end up with the same claim.** A computer that cannot take a claim over yet (the one it names is not connected here, or has
  not reported that it is awake) keeps it and takes it over with the next report or connection (`HotState::defer_focus`, `take_deferred`).
  Every computer repeats what it believes as an ordinary `Focus` behind its availability report: once a second for five seconds after
  anything changed, then every ten seconds (`InputStatus::says_focus`). A claim that is new at a report goes to the computer it names
  one report later: on another link it could overtake the grant that carries the cursor. A repeated claim is as old as it was, so it corrects a computer that
  knows less and never takes the cursor from one that knows more. The computer with the cursor says its Stay here state with it. A repair that a computer makes by itself never outbids a claim it has heard
  and could not take over; what the user does there does (`FocusSession::hear_claim`).
- The driver's keyboard always follows the cursor. With **Combine devices** on, every device in the Space acts on the focus host.
  With it off, deliberate input on another computer (a non-modifier key, a click, or at least 6 px within 200 ms) takes focus home.
- **Device call (0.8).** With Combine devices on, a click on a computer with its own pointing device sends `FocusTake` for itself at the
  current epoch (after claiming focus if it is not the agreed focus host). An unlocked `independent` peer then rejoins and grabs. A computer
  at its lock screen, asleep or blocked ignores the call. 0.7 peers ignore it too.
- **Emergency release (0.8).** After `Ctrl+Alt+Shift+Esc` no message from another computer (`Focus`, `FocusGrant`, device call) can grab this
  computer again. Only a local edge crossing, a jump key pressed here or a local click with Combine devices on ends that state. It keeps this
  computer's own devices at home and nothing more: the cursor can still be sent here and can leave again. (0.8.0 to 0.8.6-beta.1 ignored the
  `FocusGrant`, and the computer that had sent it was left without a cursor.) The hotkey works in every state, and again while its modifiers
  stay down; a modifier from before the last emergency release counts for 15 seconds (`KEPT_MODIFIER_MS`).
- A 4-unit corner dead zone, a reverse-crossing cooldown and inward clearance prevent accidental bounces.
- `FocusSession::independent`: after sleep, lock, unlock or a restart, a computer's own devices stay on that computer until a
  deliberate edge crossing. A grant or focus message from another computer does not clear it. A device call does.

**Availability.** Each host reports whether it can accept input, with a serial number and a "fence", the last invalidated focus epoch.
A fence a computer makes up itself when a lease ends lasts only until the next report (`lease_fence`), because nobody else has it.
If the focus host sleeps, the awake side takes focus back without needing a reply. Input workers also renew a lease: seven seconds without
a report makes a peer unavailable even when its socket is alive. A locked Mac with its screen on can still be driven by peers.
A locked Windows host cannot, because its secure desktop refuses injected input.

**Hand-off carry.** When the focus host gives the cursor back to the computer that drives it, the driver keeps sending motion for the old
epoch until the grant arrives. The old focus host does not drop it: for one second (`HANDOFF_CARRY_WINDOW_MS`) it adds that travel, and the
part of the crossing move the edge cut off (`blocked_remainder`), to its own cumulative motion for the new epoch and sends it over TCP
(`ReceiverTracker::begin_handoff` / `carry_handoff_motion`, `FocusSession::carry_handoff_motion`, `handle_remote_motion` in `engine.rs`).
With Combine devices off only two kinds of travel are carried: travel that goes back to the computer that made it, and the driver's own
travel that follows the cursor on to a third computer. The new focus host accepts motion from the host that granted it the cursor for two
seconds (`note_grant_sender`, `accepts_handoff_motion`).

**Hand-off echo.** When the cursor goes home to the computer that drives it, the carry alone costs a second round trip: what the driver
sent before it heard of the grant goes to the old focus host and comes back. If the hand turns in that time, the driver crosses again from
a position that is not complete. So the old focus host sends, right behind the grant, how much of the driver's motion stream it applied
(`ReceiverTracker::echo_handoff`: the old epoch, the last sequence number, the cumulative motion). The driver subtracts that from what it
sent and applies the difference to its own cursor at once (`FocusSession::take_echoed_travel`); the old focus host carries nothing more
of that stream. The echo is an ordinary `Motion` for the epoch that just ended, sent over TCP, so the wire has no new message. A computer
announces that it understands the echo with a beacon when a peer connects (`handoff_echo_beacon`: a `Motion` with epoch 0 and sequence
number 0, which every receiver ignores), and an echo is sent only to peers that sent the beacon: 0.8.5 and older keep the carry alone. An
echo that overtakes its grant waits for it (`hold_early_echo`). An echo is taken only within two seconds of the grant, the time in
which the granting computer may return travel at all; the amount in it is that computer's word. `SEAM_HANDOFF_ECHO=off` disables both sides.

A crossing made with a computer's own device works the same way (0.8.3): the border stops the cursor part of the way through the crossing
move, and `on_local_move_at` sends the rest (`blocked_remainder` against the previous cursor position) as the first sample of its motion
stream for the new epoch, over TCP right behind the grant. Later samples go over UDP as usual; motion is cumulative, so either order works.

**Early motion.** UDP motion can reach the new focus host before the TCP grant that starts its epoch. Such samples are not dropped: the
receiver keeps them per peer, in order, up to 256 of one epoch (`ReceiverTracker::hold_early_motion`), and applies them right after the
grant is placed (`take_early_motion`) when the newest is no older than 500 ms, through the normal path, so the sender's permission is
checked then. They are applied one by one because the newest alone is the right total but not the path: a hand that went in and back
out before the grant arrived would show as one move straight out of the entry edge, which the entry guard refuses. Motion gets that
far ahead of a grant when it travels another way (the multipath prototype below) or when the grant waits for a retransmission.

**Placement.** The hidden cursor is parked at the centre of a display while grabbed (macOS: the display the cursor is on, see
`park_display_center`). A late park must never overwrite the entry warp:
on release the platform orders in-flight parks first, and grab generations invalidate stale ones. Any new code that moves the
real cursor must respect that ordering.

**The park warp and the next report.** A park is a warp, and the first device report after a warp can carry the warp's displacement on
top of the hand's motion. On macOS `seam_platform::warp::ParkWarpFilter` remembers the displacement at warp time and subtracts it from
the first report that contains it; it tells "displacement plus hand" from "hand only" by the hand's motion just before the grab, so it
works at any speed and also when the system adds nothing. Only the first report located at the park point is asked: reports located
elsewhere were made before the warp and leave the displacement owed, and once one at the park point was the hand's own, nothing is
owed any more. Behind it the focus session has one more check
(`FocusSession::without_reverse_lunge`): the first report after this computer's own device took the cursor across a border may not go
back towards that border by 120 units or more and further than the crossing move reached beyond it. A focus change in between ends the check.
macOS also keeps the mouse apart from the cursor for a quarter second after a warp, which would hold a cursor that comes home in that
time at its entry point. `ffi::set_local_events_suppression` sets the process-wide interval to zero at a release and back to 0.25 s
before every park (`macos::logic::Suppression`, switch `SEAM_MAC_SUPPRESSION`; type-checked only).
For one second after such a release the tap also runs `standstill::StandstillRepair` (pure logic in `seam-platform/src/standstill.rs`,
shared with the bench's simulated macOS): hand reports that keep one location while their deltas point into a display are a
standing cursor. It associates mouse and cursor again and, if that does not help, sends `CapturedEvent::CarryMove` in place of
each such report. A held mouse button (down at the release, pressed, or a drag report) ends it for that release, and so does a
cursor found hidden before any of its moves: the program under the cursor may hold it. The engine queues `InjectJob::LocalCarry`; the inject thread moves the cursor with `Inject::carry_local_move` and
hands the result to `FocusSession::on_local_move_at`, so the border check sees the true position (simulated and type-checked only).
Every such release also gets one row in `cursor-return.tsv` in the config directory (`standstill::ReturnWatch` in the tap,
`Capture::take_cursor_return_rows`, `seam-daemon/src/cursor_return_diagnostics.rs`; flushed by the safety loop and at shutdown):
how many reports came, how many left the cursor standing and for how long, and what the repair did. Numbers and fixed words only.
On Windows and macOS a separate `cursor-crossing.tsv` observes a focus return and its first departure
within one second. It records the local display ordinal, edge, approximate position, rounded departure
movement, any button held and closed reason codes. No keys or button identities. The Mac tap counts
physical moves up to an attributable own entry in one atomic word. A busy park filter leaves its
release observation unknown. No decision uses these observations. Under the hot lock one producer
admits at most 60 rows per rolling minute to a 64-row ring. Only the detached `seam-crossing-log`
thread touches the files (256 KiB each, one rotation). Save logs validates the full schema.
`input-gauges.tsv` beside it has one row per active second, including an open capture gap (`seam-daemon/src/input_gauges.rs`, its own thread): on a Mac what the tap saw while grabbed
(`warp::TapGauges`, relaxed atomics only), on every computer the travel applied in one step at a grant or a return.
On Windows and macOS, `warp::CaptureGaps` also samples uncapped grabbed report gaps. A release closes the interval. A quiet hand can produce a long gap.
With `SEAM_TRACE_FOCUS=1` the app writes the `seam_focus` trace to `focus-trace.log` there (`seam-daemon/src/focus_trace_file.rs`).
On the way in, `MacInject` places the cursor with a posted event. A device report of the Mac right after it makes the injector read
the cursor from the system; a reading within 30 ms that still shows the place from before the placement is not believed
(`macos::logic::reading_predates_placement`).
On Windows the park is a `SetCursorPos`, and the trouble is the other way round: a sample that Windows computed before the park
(or, after a release, before the entry placement) arrives measured from the old place. `HookState` drops it; whether the first
sample after the cursor was moved is such a leftover is decided by `seam_platform::warp::sample_from_before_move`, from the hand's
previous report, at any speed. A move another program injected, or one without motion, does not count as that first sample.

**Crossing bench.** `crates/seam-daemon/src/tests/crossing_bench.rs` drives real engines with scripted hands through mock hosts that
park, warp and drop samples like macOS and Windows do (`mock::OsPointerModel`), over clean, delayed and bursty links
(`engine/test_link.rs`), and compares the result with a model of one wide desktop. Any change to crossings, parking, the hand-off or
the motion stream must keep it green; a new platform quirk belongs in the model first.

**Pointer overlay.** Windows draws no pointer when no pointing device is attached, and injected motion does not bring it back. The engine calls
`Inject::set_pointer_overlay_armed(true)` while this computer holds the cursor, is not blocked and has a connected peer, and `false` otherwise
(`sync_pointer_overlay`: on focus transitions, when a peer's `Focus` confirms the state, in the periodic safety loop, on shutdown; never per
motion event). It is first armed only once a connected peer has sent its availability and its `Focus` (`InputStatus::focus_settled_with`):
right after a link comes up both sides still believe they hold the cursor. Once armed it stays armed while a link is replaced. While armed, the Windows backend's
`seam-pointer-overlay` thread polls the OS cursor state (every 500 ms while Windows draws its own pointer, every 4 ms while it draws ours and the
cursor moves) and shows the current cursor image in a click-through, topmost layered window only when Windows shows no pointer because no mouse is
present. It changes no system setting, so there is nothing to restore after a crash: the window dies with the process. macOS needs none of this.
The window is excluded from Aero Peek, and a resting pointer is raised again when a visible window above it overlaps (`RaisePolicy`, with a
back-off). Surfaces Windows keeps in a higher band (Start menu and similar) still cover it. The thread checks on every reading that the window
still exists, is visible and is where it was put, recreates or re-places it otherwise, retries a failed create every 2 s, ignores `WM_CLOSE`,
and repaints after a display, DPI, theme or power message and every 2 s while resting.
Diagnostics: every arm and disarm (engine) and every show, hide, raise, cover and recreate (window) goes with its reason to
`pointer-overlay.tsv` in the config directory (`seam-daemon/src/overlay_diagnostics.rs`, `Inject::take_pointer_overlay_events`; the safety loop
moves the events, the `seam-overlay-log` thread writes; one rotation at 1 MiB; written on Windows only).

**Focus cue.** With the local option `focusCue` (default off) a computer shows a short light where the cursor arrives, and a short message when
one of its Seam hotkeys is refused or turns "Stay here" on or off. `seam-core/src/cue.rs` decides all of it without a system: `CueStage`
holds at most one cue, gives its light for a moment passed in by the caller, and drops it when its display changes; `CuePicture` paints the pixels. The engine calls
`focus_cue::sync` after every focus transition; when "the cursor is here" changed, it queues a note for the `seam-focus-cue` thread,
which does everything else through `CueSurface` (`Displays::cue_surface()`; `None` on Linux). No input thread waits for that thread,
and with the option off the whole cost is one atomic load per focus change. Windows: a click-through layered window made for each cue and
destroyed after it. macOS: a non-activating panel driven through a mailbox on the main queue; Core Animation plays the cue. If any of it
fails there is no cue and nothing else changes.

## Input path
```
OS hook thread → focus state → UDP motion (or TCP for keys, buttons, scroll) → peer → seam-inject thread → OS injection
```
- Hook callbacks must return quickly. Windows silently removes slow low-level hooks.
- Motion carries **cumulative** deltas, so a lost packet is repaired by the next one. Keys, buttons and scroll use ordered TCP and also carry the motion checkpoint.
- **Motion replay.** A radio stall delivers all of its motion packets within a millisecond. When such a bunch (packets less than 1 ms apart)
  follows a delivery gap of 16 ms or more, `seam-inject` releases it three times faster than it was sent, in send order, instead of at once, so
  the pointer sweeps along the missed path. Otherwise packets pass straight through. No packet is held longer than 80 ms, and every other job
  (click, key, scroll, focus change) flushes the queue first, so it sees the pointer where the motion left it. `SEAM_MOTION_REPLAY=off` disables it.
  From the third stall of 50 ms or more in a row (each within 2 s of the previous one), from the second when it follows the first within
  1 s, and from the first for 10 s after such an episode, it stops catching up, and it stays that way for the whole session: for 10 s
  after the last stall seen, or until motion has arrived evenly for 0.45 s. A session that ends in the middle of a movement shows what
  is still held 25% faster than the hand made it, until the pointer has caught up (`SEAM_MOTION_EXIT=off`: 0.6 s and a catch-up at the
  replay speed). A movement that starts in that time starts as late as the
  playout limit, so the stall it meets does not freeze it (a stall can only be seen while the hand moves). A delivery gap starts an episode only when at least four packets arrive together after it: a pause of the hand followed
  by two packets that a retry pushed together is not a stall (`Tuning`; `SEAM_MOTION_EPISODE=0.8.5` restores the 0.8.5 rules). Then each bunch is released over the
  time its stall lasted and the motion behind it keeps its own spacing, so the pointer moves evenly, as late as the longest stall and never
  more than 60 ms (`STEADY_DELAY`; a longer stall shows as a freeze of the difference). 300 ms after the last stall the queue catches up
  again. `SEAM_MOTION_STEADY=off` keeps catching up after every stall; a number from 20 to 80 sets the limit in milliseconds.
  While the hand rests no motion can show a stall, but the driver's computer then sends a UDP keepalive every 100 ms with its own clock
  in it. `seam-net` hands each one's offset (arrival minus stamp) to the engine as `NetInputEvent::LinkDelay`, the engine queues it for
  `seam-inject` like motion (droppable, never flushes the replay), and `MotionReplay::link_sample` keeps per link the best offset of the
  last 20 s. Two keepalives 40 ms later than that, 150 ms or more apart and within a second, start the session before the hand moves; ten
  punctual ones in a row end a session that only keepalives showed (`SEAM_MOTION_IDLE=off` ignores them). A new or lost connection forgets
  the link's samples. Off by default: `SEAM_MOTION_PHASE=on` learns the rhythm of the absences (two per 0.52 s) from the stalls motion shows
  and makes the session's delay latest when one is due (`Phase`, `PhaseTuning`).
  `engine/weak_link_bench.rs` measures all of this in virtual time: a scripted hand with clicks and typing, a model of the sender and of
  eleven weak links, and the real replay; it prints delay, frozen and jump frames, unevenness and key delay for 0.8.5's rules and today's.
  Its ignored test `pointer_delay_round` prints the paired table of an improvement round (candidates side by side, hand busy and resting).
- Injected events are tagged with `SEAM_MAGIC`, so capture ignores our own events.
- Keys are USB HID usages. `ModifierLayout` converts between operating systems: positional (default), Ctrl/Cmd swap, or none.
  It belongs to the Space and is applied once, by the computer that captures the key.
- **Shortcut translation** ("By meaning" in Settings, `options.shortcutTranslation`, local, off by default) runs on the computer
  that is controlled and only for keys that arrive from a computer of the other kind. `seam-core/src/shortcuts.rs` is the pure
  translator: it undoes the Space layout (modifier presses only), maps modifiers by fixed rules (Command ⇄ Ctrl, Option ⇄ Alt, the
  Windows key → the Mac's Control) and looks chords up in `shortcuts/table.rs`, a data table with one row per meaning and a column
  per system (Mac, Windows, Linux) plus sources. Every output key goes through one reference count, so no key can go down twice,
  go up without having gone down, or stay down. `seam-daemon/src/engine/shortcuts.rs` keeps one translator per other computer;
  with the option off and none alive the key path costs two atomic loads more. Every release of a remote key, also the ones the
  receiver makes up (`ReleaseAll`, a lost link, a silent control stream, unavailable input, shutdown), passes through
  `inject_remote_releases`, because the keys that are down are not the keys that arrived. Keys relayed through a third computer
  and keys of the local keyboard are never translated. Win+L is reserved by Windows, so "lock" calls `Inject::lock_screen()`.
  The list in the app (`get_shortcuts`) is `shortcuts::describe()`, made from the same table.

- `ScrollEvent` keeps the device class and gesture phases, so a mouse looks like a mouse and a trackpad like a trackpad.
- **Input from other computers** (`options.feel`, local, never sent, default changes nothing): pointer speed, scroll speed and
  scroll direction, applied on the computer that is controlled as the last step before injection. Motion between computers is
  always in *hand units*, the travel as the device's own computer measured it. `apply_injected_motion_and_check_crossing` turns it
  into screen units, moves the real cursor, and turns what a border cut off back into hand units before it is handed on. The
  computer with the cursor decides crossings from the real cursor and nobody else keeps a position, so a speed cannot make two
  computers disagree: one screen is `width / speed` hand units wide. Anything added to the motion path must keep to this rule.
  A computer's own travel that comes back with the cursor is told apart by `FocusSession::returns_own_travel` and keeps its
  own speed. `Inject::keep_remainders` is on while a speed is not 100 %, so that fractions of a wheel step survive a pause.
  `tests/feel_bench.rs` drives it with random hands against a reference that knows only the sum of the travel.


## Network
| Lane | Transport | Contents |
|---|---|---|
| Control | TCP 24800, Noise `XXpsk3` (X25519, ChaCha20-Poly1305, BLAKE2s), postcard frames up to 64 KiB | Focus, keys, layout, options, availability, offers |
| Input | UDP 24800, ChaCha20-Poly1305, 1024-packet replay window, DSCP EF | Pointer motion. Falls back to TCP if UDP is blocked |
| Audio | Same UDP session keys, separate nonces, replay window and send socket, DSCP AF41 | Opus frames, timing reports |
| Bulk | Separate TCP listener, normally 24801, own Noise session, static key pinning and per-peer token, DSCP CS1 | Clipboard payloads and files |

- Discovery uses mDNS `_seam._tcp.local.` (UDP 5353). Connecting by IP is the fallback.
- `SEAM_DSCP=off` leaves every socket unmarked (a hardware experiment switch).
- macOS only (type-checked, never run): sockets also declare their kind of traffic with `SO_NET_SERVICE_TYPE` (`qos::ServiceType`: voice for
  UDP input, signaling for control, responsive audio/video for audio, nothing for bulk), which is what macOS uses to pick the Wi-Fi access
  category. `SEAM_SERVICE_TYPE=off` skips it. Seam's mDNS daemon is kept off the peer-to-peer interfaces `awdl0` and `llw0`.
- **Prototype, off by default (`SEAM_MULTIPATH=1` on both computers; simulated only, never run on two computers):** input over every
  path the two computers share. Each side announces itself with a marked bench ping, then offers its other interface addresses; each
  offered address is probed four times a second on datagram lane 2 and is a live path for 1 s after an answer. Motion datagrams are
  sent unchanged to every live path (the replay window keeps the first copy). Keys, buttons and scroll stay on the control stream
  and, while a further path is live, are also sent as datagrams with the two events before them; both ends number them by counting
  them in stream order together with the focus and availability changes between them, so the first copy is applied once, in order,
  and never ahead of a focus change. Datagrams from a further path deliver their payload only: peer timeout and the reply address
  stay tied to the first path. A datagram from an address other than the peer's reaches the key check only on the input and probe
  lanes and only from a peer that announced multipath; only local-network addresses (private, link-local, unique local) are offered
  or probed, and a peer's list gains addresses at most once a second. Without the switch nothing of this is sent. The hand-off echo and its beacon are `Motion` messages on
  the control stream: the key lane does not count them, the datagram replay window never sees them, and they arrive once, behind their
  grant, with the switch on or off (tested on loopback with a second path). `seam-net/src/multipath.rs`;
  
- Full mesh. Pings every 250 ms, a peer times out after 4 s without any traffic.
- **Keeping and losing a link** (simulated only). Three clocks run per peer, all
  in `seam-net/src/node.rs`. *Any traffic*: 4 s without a ping or a datagram ends the link (`peer_reader_loop`). *The control
  stream*: 6 s (1.5 peer timeouts, never under four ping intervals) without a message on the stream ends it too, even while
  datagrams flow, because keys, buttons and the focus travel only there (`control_stall_limit`, `SEAM_CONTROL_TIMEOUT_MS=0` for
  the old rule). *Held keys*: after 1 s of stream silence the ping task reports `NetInputEvent::ControlSilent` once, and the
  engine releases that peer's held keys that repeat, which is everything but modifiers; buttons and modifiers stay until the link
  ends (`ReceiverTracker::on_peer_control_silent`, `SEAM_HELD_KEY_GUARD_MS=0`). When a link ends, every key and button of that
  peer is released and the focus is repaired by the computers that share it: a computer that neither drives nor holds the cursor
  leaves it alone while it still sees the other of the two (`availability.rs`, `bystander_keeps_focus`,
  `SEAM_BYSTANDER_REPAIRS_FOCUS=1`).
- **Dialling.** The lower `HostId` dials. A peer's addresses are tried in order of preference (last that worked, older ones, then
  announced ones), each starting 150 ms after the one before or at once when that one failed; the first that answers runs the
  handshake (`connect_first`, `SEAM_DIAL_STAGGER_MS=0` for one at a time). An announcement with an address not yet being tried
  restarts the round, at most once in 2 s. A peer known from a typed address and from discovery is dialled by discovery's
  dialler alone (`SharedState::discovery_dials`, `SEAM_DIAL_TWICE=1`), so a drop is followed by one connection. Pause between
  rounds: 100 ms growing to 2 s; an mDNS announcement or a system wake ends the pause. Saved addresses are redialled in the background; an address that does not answer is reported as `DialError { unreachable: true }` and the engine stays quiet about it.
  Off by default, `SEAM_DIAL_LAN=on` lets a reconnect whose first address goes through a tunnel race one extra connect to a local address authenticated earlier in this run (`node/lan.rs`); the usual handshake still decides.
- Bulk traffic is paced against measured delay so that it does not disturb input. The first file chunk is 32 KiB (`FIRST_CHUNK`), so that data starts early.
- The receipt timer covers Motion only. It starts at UDP receive return or TCP frame decode. Reliable event checkpoints have no receipt. A move-only receipt follows the payload in `InjectJob`, `MotionReplay` (even on reorder) and `ReceiverTracker` (even before a grant). It ends immediately before `move_rel_checked`. It cannot measure sender time, kernel queues or display latency. It never controls playout. The logger (and the dialler, only with `SEAM_DIAL_LAN=on`) classifies the TCP endpoints via `seam-net/src/path.rs`, using the exact local interface for subnet membership. The primary UDP target has the same normalized peer address.
- Link diagnostics: once a second, per connected peer, a row of numbers goes to `link-quality.tsv` in the config directory (round trip, one-way keepalive offset, packets, loss, drops, how late the UDP, net and control loops woke, queue waits, bytes per channel, motion held for replay; no names or addresses). The existing counters live in `seam-net/src/stats.rs`. `seam-net/src/gauges.rs` adds relaxed atomics, an independent 64-entry Ping ring under the existing guard and a bounded table of pending motion receipts. When connected, a tick on the control runtime drains them and the `seam-link-log` thread writes (`seam-daemon/src/link_diagnostics.rs`). One rotation at 4 MiB, and one when a new version changes the columns. The same tick feeds `LinkStability`: a link with 8 or more seconds holding a heartbeat over 50 ms within two minutes is reported as `linkHint` on that peer in the snapshot (`peerUnstable` when another link of this computer is calm, `localUnstable` when all of its links burst together, `unstable` otherwise), and the connection popover shows one line for it.
- **Optional receiver recovery** (`engine/motion_skip.rs`). Off by default. Require a local receipt gap minus a normal packet interval of at least 200 ms, no intervening keepalive from that peer and at least six advancing packets within 50 ms covering at least 200 reports at 1 kHz. Faster measured rates need more reports. Only a waiting prefix whose estimated injection time exceeds the same bound can jump. Multiply its length by the lower median of the last nine completed motion calls (at least five in five seconds). Playback continues while the burst fills. A 1 ms break, an ordered event or 50 ms ends collection. At most one jump per stretch between events, and at least a second between separate episodes. Evidence expires after three seconds. Only ordinary motion at normal speed within the current display qualifies. Edges, held keys or buttons, grants and uncertain state prevent a jump. The virtual bench selects the same rule with `Setup.tuning.skip_after`. No wire or sender clock changes.
- **Sustained TCP fallback** (`seam-daemon/src/engine/slow_channel.rs`). The one-second tick tracks outgoing TCP and estimated incoming fallback independently. Incoming uses the last UDP input bit we successfully wrote in a Ping or Pong (`peer_udp_report`). A first negative report excludes the initial two-second grace from its age. Starting the estimate requires an incoming Ping or matched Pong that tick. Neither delivery nor the peer's transport is known. Each episode appears after five seconds and clears after three seconds of recovery. `slowChannel.sinceMs` gives the earliest Unix start in milliseconds among visible episodes. Its optional `direction` combines live `link.transport` TCP (`out`) with a visible incoming episode (`in`), or `both`. It can be absent for about four seconds during local recovery alone (three seconds plus a tick). The tick reads transport and its start time together from one atomic. A member can change the label roughly once a second. This affects display only. Disconnect or a new peer record clears it immediately. A busy state lock defers sampling until the next tick. A transition publishes `SnapshotChanged` even with connection tips off or the log writer closed. No input hook, protocol or transport decision uses this field.
- **AWDL sessions** (`seam-daemon/src/awdl.rs`, fed by the same tick; simulated and, on macOS, type-checked only). While Apple's
  peer-to-peer Wi-Fi runs on a Mac (Handoff, AirPlay Receiver), its radio leaves the network's channel on a grid of about 262 ms
  for 60 to 100 ms at a time. Every TCP heartbeat and every idle UDP keepalive is kept as a timed delay sample
  (`seam_net::DelaySample`, up to 20 per link and second, drained with the telemetry). `LinkRhythm` keeps 20 s of them per link,
  takes the smallest delay of each kind as the floor, and calls a sample held up at 20 ms above it and punctual below 8 ms. For
  every period from 256 to 268 ms it folds the send times on the cycle and measures how far the mean direction of the held-up
  samples lies from that of the punctual ones; a distance of 0.8 or more that is also far above chance for the number of samples
  (and at least 10 of each kind, an episode of 3 s, at most 2 lost packets) is the rhythm. On a Mac, `AwdlWatch` also reads the
  `awdl0` sent-packet counter (`seam_net::awdl_tx_packets`: one `getifaddrs` call a second while a peer is connected) and names
  a session when the counter and held-up seconds agree: calm, then three held-up seconds of four with the counter rising in two
  of the four seconds around the first; or the counter rising in five seconds running with four of them held up; or a link with
  the rhythm and a counter that rose in the last 20 s. A second is held up when a sample waited 30 to 130 ms with no loss in
  the last 2.5 s, or when motion arrived in a bunch. The result is `linkHint` `peerAwdl` (the rhythm on a link whose other end is
  a Mac) or `localAwdl` (this Mac), kept for 5 minutes after the last such second and shown instead of the plain hint: the
  popover then has one sentence about the cause, a "What helps" list and "Don't show again", which turns
  `options.connectionTips` off (local, default on, also a switch in Settings). Nothing is sent for any of this and no peer is
  told: each computer decides from its own measurements. Four columns of `link-quality.tsv` record it (`awdl_tx_pkts`,
  `awdl_rhythm`, `awdl_period_us`, `awdl_session`).


**Security.** Each install has X25519 and Ed25519 identities. Joining needs the code plus the optional password, turned into a 32-byte `join_psk` with Argon2id.
On `CONN_MODE_JOIN` (`0x02`), the joiner and Space owner first run a 2-message asymmetric SPAKE2 (`Ed25519Group`) prelude over `join_psk` (with explicit role identities `seam-join-initiator-v8` / `seam-join-owner-v8`), then derive the Noise `XXpsk3` PSK via `SHA-256("seam-join-noise-psk-v8\0" || spake2_key)`. Non-owners and join-backed-off owners close `CONN_MODE_JOIN` immediately after the mode byte before reading or sending any PAKE bytes.
A join attempt is counted against the owner's limits (per address, per IPv6 `/64`, global) when its mode byte arrives (`IpBackoffTracker::begin_join`), and only an admission takes the count back.
The owner advertises a tag of the code in mDNS (TXT `jt`), also while joining is closed; members never do. The tag is 4 bytes of `Argon2id(code, salt "seam-code-tag-v3", 64 MiB, 3 passes)`: slow enough that the code cannot be searched from a recorded tag, and too short to confirm a guess, so another Space with the same tag is just one more candidate that fails the handshake. A joiner also accepts the tag of 0.8.4 and older (TXT `join`, one SHA-256 of the code), to find an owner that has not updated; nothing sends it any more, so a joiner on 0.8.4 or older does not find a 0.8.5 owner by code ("Connect by IP" still works). The mDNS record carries no computer name.
Membership is a `SpaceState` signed by the Space owner, who can close joining and remove members. Removing a member closes joining, makes a new join code with the same password (`Engine::remove_member`; the removed computer knows the old one) and puts its static key on an owner-side denylist; turning joining back on clears that list. When the password is not in the owner's store, no new code can be made: `Config::new_code_required` then keeps joining closed until the owner makes one (`Snapshot::code_advice`). Joining that is on turns itself off when a computer joins and after 10 minutes (`set_allow_joins`, `close_joins_after_deadline`, `Snapshot::joins_auto_closed`). A member clears its copy of the code once the owner may have changed it (`member_code_still_current`). Members then use `CONN_MODE_MEMBER` (`0x01`) with a shared `member_psk` directly in Noise `XXpsk3`.

**Joining and its failures.** `join_space_with_candidates` (`seam-net/src/membership.rs`) dials every candidate as soon as it is known: computers whose mDNS record carries the tag of the typed code, and addresses typed by the user. Connections to one computer's addresses race 250 ms apart and the handshake runs once. An admission, or an encrypted reply from the owner, returns at once. After a computer turns the join down without such a reply, the joiner listens for more candidates until 0.5 s from the start and 0.3 s after that answer (1.5 s when nothing answered; at most the 4 s discovery window), then reports a `JoinError`. Reasons from the owner's encrypted reply, so only for a joiner with the right code and password: `joinsClosed`, `removed` and `spaceFull` (the last two are fixed texts in `JoinReply::Rejected`, see `JOIN_REPLY_REMOVED`), `versionMismatch`. Reasons worked out on the joiner: a computer advertising the code rejected the handshake (`wrongPassword`), a typed address did (`wrongCredentials`), nothing advertises the code (`spaceNotFound`), the owner closed before the handshake because its rate limit is active (`tooManyAttempts`), no connection (`unreachable`). `Engine::cancel_join` ends a running join. Texts: `joinMessages` in `ui/app.js`.

**The owner's password.** `config.json` holds only the Argon2id join key. So that the owner can look the password up (Settings, eye and copy buttons, `get_space_password`), `seam-daemon/src/password_vault.rs` keeps it in the OS store: a DPAPI-encrypted `space-password.bin` on Windows, a Keychain item on macOS, memory elsewhere and in every engine not started through `Engine::start`. `Engine::space_password` refuses any computer but the owner's. The password is in no snapshot, log or network message.


**Protocol history:** 2 = 0.1, 3 = 0.2, 4 = 0.3, 5 = 0.4, 6 = 0.5, 7 = 0.6 and 0.7, 8 = 0.8 (SPAKE2 join prelude). `Message` in `seam-proto/src/types.rs` is append-only.

## Clipboard and files
Text, HTML and PNG up to 32 MiB are pushed over the bulk lane when focus moves. For files, copying only publishes a list of names and sizes.
The data moves when the other side pastes. Selections up to 32 MiB may be prefetched when focus arrives.
- Windows offers OLE virtual files with a delayed `CF_HDROP` fallback. macOS uses pasteboard file promises with a lazy file URL fallback.
  Linux fetches the files first and then offers their paths (see [Linux](#linux)).
- Every file is checked with BLAKE3 and its name is sanitised. Fallback files land in `Downloads/Seam`.
- Offers are ordered by a sequence number that every computer restarts from zero with the app. When a peer disconnects, its last offer is forgotten (and the applied-sequence floor, once no offer is left), so what it copies after a restart is accepted.
- A local file copy that cannot be offered (over the limit, too many files, unreadable) raises one `EngineEvent::Error` per copy; the message never names files.
- Content fingerprints and delivered IDs prevent echo loops. Do not weaken them.

**Private marks.** A password manager marks what it copies so that nothing records it. `ClipboardBackend::read_marked` returns
the content and that mark; the names are in `seam-clipboard/src/marks.rs`. The mark is not part of the content, so the sender puts
it into the free-text `summary_name` of the bulk header: "Copied text" or "Private text" ("Copied image.png", "Private image.png").
A plain "Text" or "Image.png" is what 0.8.5 and older send and means "unknown". The header is the same bytes as before, and a
version that does not know the names only shows them. The receiver remembers the name of each transfer under way
(`HistoryKeeper::announce`, whether or not its history is on) and writes private content with `ClipboardBackend::write_marked`,
which sets that system's own marks: on Windows `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore`,
`CanIncludeInClipboardHistory` = 0 and `CanUploadToCloudClipboard` = 0, set before the content; on macOS
`org.nspasteboard.ConcealedType` on the same pasteboard item; on X11 the target `x-kde-passwordManagerHint` with the value
`secret`, which Klipper and the managers that follow it honour (X11 has no mark that every desktop honours). "Unknown" is written
without marks, as always. A mark that is found after the copy was delivered clears that peer's delivered ID, so the copy goes
there again with the mark. Files carry no mark.

**Clipboard history (off by default, per computer, memory only).** `ClipboardHistory` is a pure store with all the rules: 20 items,
64 MiB together, 16 MiB each, 8 hours, no duplicates, refused secrets as hashes. `HistoryKeeper` feeds it under its own lock, which
is never held together with the clipboard state, the system clipboard or the network, and which input threads never take. A ticket
taken before the clipboard is read is void after a wipe. Content with a private mark (previous paragraph) is never kept, on the
computer where it was copied or on one that receives it; a name from an older version means "unknown" and is not kept either.
Putting an item back goes through `publish_local` like a copy; `write_order` keeps it and
received content from overtaking each other. The list is not part of `Snapshot`: the UI asks for it (`clipboard_history`) while its tab is
shown, after the content-free event `clipboard-history`. The hotkey opens the list on the computer with the cursor, through a
`Motion` note like those of "Stay here" (`cum_dx` 20 and 21).

**Dragging files (experimental, off by default; only the half that needs no crossing).** `options.fileDrag` is not in the UI yet.
Nothing notices a drag or starts one: the crossing code will call `Engine::file_drag_begin` on the computer that has the files and
`Engine::file_drag_drop` on the other.
- **Wire.** Four variants at the end of `Message` (indices 29 to 32, pinned in `seam-proto/tests/message_indices.rs`):
  `FileDragStart` (input path, behind the grant), `FileDragOffer` (the list of names, in fragments), `FileDragPicture` (at most
  48 KiB and 288 x 192) and `FileDragNote` (plain numbers). An older Seam would drop the link on any of them, so they go only to a
  peer whose announcement is live: a `Motion` note with `cum_dx` 30 and the limit in MiB in the payload of a NaN in `cum_dy`
  (`seam_core::file_drag`). With the option off no note is sent at all; a zero note is sent only to take back one sent on this
  connection. What a peer announced is forgotten when the connection ends.
- **The table** (`clipboard/file_drag.rs`, `FileDrags`) has its own lock and is never touched by a copy, an offer or a paste. A
  drag is bound to one peer, one focus epoch and one random number; it is served once and ends on cancel, on disconnect, when the
  cursor leaves without a drop, after 10 minutes without a drop, and 30 seconds after a drop if its bytes are still not under way.
  At most four drags per peer each way. A `FileDragStart` counts only from the computer that sent the grant of the focus this
  computer holds, within the hand-off window (`engine/file_drag.rs`); the sender's table sends it itself, through the connection
  whose announcement it holds. The inject thread calls into the table, so its lock is held only for a few map operations: lists
  are checked, fragments built and headers compared outside it, and nothing those calls do touches a disk on the calling thread.
- **The transfer slot.** A bulk transfer whose number has the top bit set belongs to a drag: `accept_transfer`, `inbound_cancel` and
  `on_inbound_finished` hand it to the table before any rule of the clipboard, and only while the option is on. The table takes it
  only for an accepted drag of that peer that asked for its bytes, with exactly the announced list. Drags have a byte budget of
  their own. The clipboard is never written.
- **Receiving.** Up to 32 MiB is fetched when the drag is accepted, more only at the drop. The bytes are staged in
  `Downloads/Seam/.seam-incoming-*` and moved in by `commit_staged_roots` (the same code a paste uses) only after the drop. Before
  accepting, `DiskProbe` (`clipboard/disk_space.rs`) is asked for free space and for the FAT32 limit of 4 GiB per file.
- **Limit.** `clipboard_max_file_mb`, the smaller of the two computers; refusals carry a reason (`DragReason`).
- **Origin mark** (`seam-clipboard/src/origin.rs`, drags only): a received program gets `Zone.Identifier` with `ZoneId=3` on
  Windows (run in tests) or `com.apple.quarantine` on macOS (type-checked only) when its staged file is created, before it has its
  final name, and again under its final name (an identical file that already lay in the folder is reused, and gets the mark too).
  What counts as a program is a list of extensions and bundle folders, judged as the system reads the name, also when the name is
  nothing but the extension. A disk that keeps no marks does not fail the copy. No error of a drag names a file.
- **`DragBackend`** (`seam-clipboard/src/drag.rs`): probe, reading paths, ending the source drag. `MockDrag` for tests; the native
  backends answer "nothing" for now.

## Audio
```
WASAPI loopback / Core Audio process tap / sink monitor (Linux) → 10 ms frames → Opus + FEC → UDP → jitter buffer → mixer → device FIFO → cpal output (Linux: sound server stream)
```
- One host in the Space is the output. The others send, and a sending Windows PC mutes its own speakers and restores them afterwards, also after a crash.
- `deadlines.rs`: every frame has an age limit measured from its capture time. The sender drops audio older than 40 ms relative to the
  learned device lag. The receiver expires audio 200 ms above the learned transit floor and re-anchors after about 0.75 s of sustained change.
  These two learned floors matter: absolute limits would silence devices that are simply slow.
- `jitter.rs`: keeps a 40 ms software buffer target on healthy links and after isolated stalls, and temporarily retains adaptive burst headroom
  (up to 130 ms, below the 200 ms deadline) from the third network stall or delay jump in a row, each within 2 s of the previous one (or while the reserve of the episode is still held, which is 3 s), draining back to 40 ms once the link settles.
  The reserve covers the largest stall of the last 2 to 4 s, and whatever it no longer needs is spliced out at once.
- Output: `cpal` on the default device. On macOS the stream asks for 10 ms callbacks (`rate / 100` frames) so that device requests line up with
  the 10 ms mixer frames; if the device refuses, it keeps its own size (normally 512 frames). WASAPI shared mode already uses 10 ms periods.
- Delay statistics without any audio content are written once a second to `audio-delay.tsv` in the config directory.

## Threads that matter
`seam-mac-capture` or the Windows hook thread (capture), `seam-net-io` (TCP), `seam-udp-tx` and `seam-udp-rx`, `seam-inject` (all injection and
focus effects), `seam-bulk-io` (files, low priority), `seam-audio-tx`, `seam-audio-rx` and `seam-audio-play`, plus clipboard watchers, the two log
writers (`seam-link-log`, `seam-overlay-log`), `seam-clip-history` (thumbnails, low priority, only while the clipboard history is on), `seam-focus-cue` once its option is on and, on Windows once needed, `seam-pointer-overlay`. Keep disk, logging and locks off the first five.

## Jump keys and "Stay here"
`seam-core/src/hotkeys.rs` holds what is pure (Seam's own hotkeys; not the shortcut translation above): a combination (`Chord`: modifiers and one HID usage), the table of actions
(`Hotkeys`, with conflict and reserved-key checks), the numbering of computers (`jump_order`, `merge_jump_order`) and the
choice of a target (`jump_choice`). `FocusSession::on_local_key_at` checks a key press against the table after the emergency
release and swallows a match; the engine's capture sink then runs it in the same lock scope (`HotState::run_hotkey` in
`seam-daemon/src/engine/jump_stay.rs`). A jump is `FocusSession::jump_to`: an ordinary focus change with the next epoch,
`FocusGrant` to the target and `Focus` to the rest, or for a jump home `Focus`, release of the grab and the cursor put back
(the capture thread waits up to 50 ms for the inject thread to place it). The grant names the centre of the target's main
display; a target that knows the feature lands where its cursor last was (`HotState::landing`).
"Stay here" is one flag in the focus host's session: `on_local_move_at` and `on_injected_move_blocked_at` refuse to cross
while it is set. Every focus assignment goes through `FocusSession::set_focus`, which clears it when the host changes. Its
state, and a driver's request to pin the computer it drives, travel as `StayNote` inside a `Motion` with epoch 0 and
sequence 0 (`cum_dx` 2 or 3), sent on connect and on change; a peer that never sent one is treated as too old to pin.
Refusals reach the UI as `EngineEvent::Cue` (app event `hotkey-cue`) and, with the focus cue on, the screen; the snapshot carries `stay` and `jumpOrder`;
hotkeys live in `options.hotkeys` of `config.json` and are local. UI: `ui/hotkeys.js`; tray item in `app/src-tauri/src/main.rs`.

## App and UI
**Updates (0.8).** `app/src-tauri/src/updater.rs` wraps `tauri-plugin-updater`: it checks the update manifest (`latest-v2.json`) in the latest GitHub release of the public repository at start and about every
six hours, installs only a strictly newer, signed version from allowlisted GitHub hosts, and stops the engine through the normal shutdown path before restarting.
State reaches the UI as `snapshot.update`; commands are `check_update`, `install_update` (requires `expectedVersion` matching the displayed offer) and `set_update_channel`; `ui/update.js` renders it. Releases are built by
`.github/workflows/release.yml` on a `v*` tag.

**Save logs (0.8.6).** `app/src-tauri/src/diagnostics.rs`, used by `ui/diagnostics.js`. `save_diagnostics` (no arguments) copies the numeric logs named in one constant list into one file
`Seam-logs/Seam-logs-<UTC>.txt` in Downloads and answers `{path, files, bytes}` with `path` relative to Downloads; `show_diagnostics_folder` opens that folder and never creates it. Both
reject with a bare string: `busy`, `too-soon`, `nothing`, `no-folder`, `no-access`, `disk-full`, `too-many`, `failed`. Every field is checked against its column before it is copied; a new log
or column must be added to that list and pass its tests.

**A failed update (0.8.6).** On Windows `install_on_windows` (`updater.rs`) starts the installer itself. It writes the verified bytes
to a temp folder and holds the file against replacement, then creates the installer as a **suspended** process with the plug-in's
arguments (`/P /UPDATE /R /ARGS ...`). A refusal by Windows arrives from that creation, while Seam is whole; the file is removed
again. After a yes it writes `update-restart.json`, stops the engine, lets that same process run (`ResumeThread`) and exits at
once: the installer's check for a running Seam acts immediately, so Seam does not live beside it. The suspended process is ended
if anything in between fails or panics (`SuspendedProcess` ends it when dropped). If it cannot be let run after the engine is
stopped, Seam starts its own program again without `--background` and exits (`restart_after_failed_handoff`; not
`AppHandle::restart`, which only posts a request from a pool thread). Pure parts and tests:
`app/src-tauri/src/update_attempt.rs`. The next start reads and deletes the marker (`consume_restart_marker`). Contract with the UI:
- `snapshot.update.blocked`: `null`, or a code, only together with `state` = `"error"` and `available` set. Windows refused the
  installer **before** Seam closed: Seam is running and unchanged, input sharing included. Codes: `smartAppControl` (Windows Smart
  App Control; Seam cannot determine the exact cause or override it), `appControl`
  (another application-control policy), `antivirus`, `policy`, `accessDenied`, `other`. `message` holds a plain English sentence
  for the same code. The retry button requests another install after checking for active sharing.
  The page hides manual downloads for policy, application control and antivirus blocks.
  `blockedKnown` distinguishes a remembered refusal from a fresh one. Missing means false.
- `snapshot.update.failed`: `null`, or `{to, reason, code, exe, downloadUrl}`. Set at the one start after an update for which Seam
  closed and which is not the running version; it stays until `dismiss_update_failure` or a new download (`install_update`). A
  check does not clear it.
  - `reason`: `"notApplied"` (the installer was running when Seam left, and the old version is back) or `"launchFailed"` (the
    installer could not be let run after Seam had stopped its engine; Seam restarted itself with its window shown). An installer
    that starts and dies is `notApplied`: nothing watches it.
  - `code`: `null` for `notApplied`; for `launchFailed` one of the codes above, in practice `other`. There is no `exited` code
    (it existed for one commit and nothing produces it).
  - A start with `failed` set shows the window even if it was hidden when the update began. Only `--background` (the login item)
    keeps it in the tray; then the tray icon carries a dot and the tooltip "Seam · Update not installed" until it is dismissed.
  - `exe`, where the running copy sits: `default`, `custom`, `programFiles`, `temp`, `loose` on Windows; `applications`,
    `appImage`, `other` elsewhere. `loose` and `programFiles` mean the installer updates another copy than this one.
  - `downloadUrl`: the release page of `to`, always under `https://github.com/seam-app/Seam/releases`.
- After a failed handoff, retry checks again and shows the install step.
  After a refusal, Try again requests the displayed offer and warns about active
  sharing. Policy, application control and antivirus blocks have no download link.
  Other errors can offer `open_update_download_page`. Dismissing a failure calls
  `dismiss_update_failure`. A remembered refusal remains in Settings under Details
  without repeating the fresh notification.
- Mock: `SEAM_MOCK_UPDATE_STATE=blocked`, `blocked-policy`, `blocked-known`, `failed` or `launch-failed`.

Every step is a row of `update-log.tsv` in the config folder (`unix_ms event from to running exe elevated detail`; events `start`,
`blocked`, `launch-failed`, `install-failed`, `applied`, `not-applied`; `detail` is `os-error-N` or a fixed word;
rotated once at 64 KiB). It holds versions, the kind of place and numbers, never a path or a name.

**Update channels (0.8.4).** Each computer has a channel, `options.updateChannel` in `config.json`: `stable` (default; anything that is not
exactly `beta` reads as stable) or `beta`. It is local: it is in the UI snapshot and never in a message to other computers. The updater builds
a `tauri-plugin-updater` updater per manifest at check time. Stable reads `releases/latest/download/latest-v2.json` (GitHub's "latest" is never a
pre-release). Beta reads that and `releases/download/update-channel/beta-v2.json`, each on its own, and takes the highest version, so one
missing or stale manifest costs only the beta. One rule decides what is an update, `channel_accepts`: strictly newer, and on Stable not a
pre-release. A beta is `X.Y.Z-beta.N` and sorts below `X.Y.Z`, so a beta computer gets the final version on either channel and is never moved
to an older one. Switching the channel drops what the old channel had on offer; it is refused while an update downloads or waits for its
restart. The public key and `requireSignedVersion` are the same for both channels. The release workflow publishes a `-beta.N` tag as a GitHub
pre-release and rewrites the channel manifest on every release of either kind, unless it already announces a newer version.

**Two generations of manifests (0.8.5).** The repository moved to the `seam-app` organisation after 0.8.4. A download link on `github.com`
is accepted only under one repository path, and installed copies cannot change theirs, so every release carries two sets of manifests
written by `scripts/release-manifests.py` from the same signed files: `latest-v2.json` and `beta-v2.json` for 0.8.5 and newer, with links
into the repository, and `latest.json` and `beta.json` for 0.8.4 and older, with links under the repository's former address, which GitHub
redirects. 0.8.5 and newer never read the old files and refuse their links.

`Engine` exposes a JSON `Snapshot`. The app pushes it as a `snapshot` event, and `ui/` renders from it with no other state source.
A saved Space whose network failed to start at launch is reported as `snapshot.networkError`, because that happens before the app can subscribe to events.
A `config.json` that does not parse is a typed `ConfigDamaged` error: the app shows a native dialog with the path and exits, and never rewrites the file.
Closing the window leaves the app in the tray. UI states can be built against `app/src-tauri/src/mock-space.json` with the `mock-engine` feature
(`SEAM_MOCK_SNAPSHOT=<file>` loads another snapshot; `SEAM_MOCK_LINK_HINT=peerAwdl` puts a link hint on a connected computer).


## Linux
A Linux computer is a member like any other; what differs is below. Nothing here has run on a real Linux desktop: the parts were
built and tested on GitHub's Ubuntu runner, which has no desktop, or only type-checked.

**Which backend runs** is decided once at start by `seam-platform/src/linux/session.rs` from `WAYLAND_DISPLAY` and `DISPLAY`
(`SEAM_LINUX_SESSION=x11|wayland` overrides):

| Session | Displays | Capture (drives others) | Injection (is driven) |
|---|---|---|---|
| X11 | RandR monitors, one desktop scale from `Xft.dpi` | XInput2 raw events; active pointer and keyboard grabs while the cursor is elsewhere | XTEST |
| Wayland | `wl_output` and `xdg-output` | none: `Capture::start` fails, the engine keeps this computer a receiver | two uinput devices (absolute pointer, keyboard) |
| neither | none | none | none |

`Platform::permissions` reports this in the two existing flags (`accessibility` = can be driven, `input_monitoring` = can drive
others) with a sentence for the user in `note`, which the UI shows in its "This session" banner.

**X11 (`linux/x11.rs`).** Three connections to the X server: one for the monitor watcher, one for capture, one for injection, so
that a blocked grab never delays an injected event.
- *Events:* raw motion, button and key events of all master devices (XInput2), and, while Seam holds the grab, the core events
  of the grab. The server gives each event of a device to a client once: it withholds raw events from the client that holds the
  grab. So the two streams never carry the same event twice, and both are handled at all times; an event that was queued before
  the grab changed is not lost. Events whose source is an XTEST device are Seam's own injection and are ignored: the role
  `SEAM_MAGIC` plays on Windows.
- *Position, not grabbed:* the delta is the raw event's value after the server's acceleration, not clamped to the screen, so
  pushing against a screen edge still reports movement (an absolute device such as a tablet gets a one-unit outward nudge on the
  outermost pixel). The position is worked out from those deltas for at most 20 ms at a time, and only while the pointer is at
  least 24 units inside a monitor (`PointerGuess`). Near an edge, for an absolute device, after an injected placement and when
  the 20 ms are over, the server is asked (`QueryPointer`); request sequence numbers keep motion that the answer already holds
  from being added twice. A stream of moves therefore costs a handful of round trips, not one per event.
- *Grabbed:* core `GrabPointer` and `GrabKeyboard` with an empty cursor, the pointer parked at the centre of the primary monitor
  and warped back when it strays (`GrabMotion` in `linux/logic.rs` tells the warp's own motion event from the hand's by the
  request sequence number). A grab that another program holds (an open menu) is retried five times in 20 ms, then reported as
  `EmergencyRelease`, so the engine never hides a pointer it could not take. Taking and giving up the grab is one step under a
  lock of its own (`transition`), never held while an event is handled.
- *Emergency exit:* `KeyTracker` sees `Ctrl+Alt+Shift+Esc` in both states. While grabbed, an `Esc` whose event says that Control,
  Alt and Shift are down also counts, so modifiers pressed before Seam was listening are not missed. The grab is released
  before the engine is told. If the capture thread dies by a panic, its unwinding releases the grab.
- *Injection:* XTEST. The injector trusts the position it placed last while moves follow each other within 100 ms and capture
  saw no local motion, and asks the server otherwise. An entry on a display that is not there, or on a dead connection, is
  refused.
- *If Seam ends without cleaning up:* the X server ends the grabs and the empty cursor with the connection. A key or button
  pressed through XTEST is never released by the server. So Seam keeps a **release watchdog** (`linux/watchdog.rs`): a second
  process, Seam's own program started with `--x11-release-watchdog`, that waits on a pipe whose only writing end the injector
  holds. When the pipe closes without the "nothing is held" byte (a crash, `SIGKILL`, `SIGTERM`, a logout), it releases every
  key and button the XTEST devices hold and exits. If both processes are killed in the same instant, `linux::heal_cursor` does
  the same at the next start.
- *Scroll:* XTEST has only wheel buttons, so injected scroll is whole notches with the fraction carried; precise (touchpad)
  scroll from another computer arrives as notches. Auto-repeat is the server's: `key_repeat` injects nothing.

**Sleep, screen lock, another session (`linux/session_watch.rs`).** Both backends listen to `systemd-logind` on the system bus
and tell the engine through the same `EnvironmentSink` as Windows and macOS: `PrepareForSleep` is `InputBlock::System` (a delay
lock makes the computer wait until held input is let go), `LockedHint` of the session is `InputBlock::Lock`, `Active` of the
session is `InputBlock::Session`. Without logind nothing is reported. `uptime_ms` reads `CLOCK_BOOTTIME`, which counts the time
asleep, so the engine's wake-up guard sees a sleep even then.

**Wayland (`linux/uinput.rs`, `linux/wayland.rs`).** A Wayland client can neither read the pointer nor inject, so Seam creates
kernel input devices through `/dev/uinput`: "Seam virtual pointer", an *absolute* device whose axes span the bounding box of
all monitors, and "Seam virtual keyboard". Only root may open `/dev/uinput` unless a udev rule opens it to the signed-in user.
The packages ship that rule switched off (`/usr/share/seam`), the person switches it on (`wayland-control.sh enable`, or a yes
to the install script), and removing the package switches it off. The rule cannot be narrowed to Seam: with it, every program
that person runs can create input devices. The "This session" banner says so.
Seam keeps its own model of where the pointer is (`UinputInject`), moves the model by each remote delta, clamps it to the monitors
and sends the result as an absolute position; the outer edge the model pushes against is the crossing. Nothing can confirm the
model: a local mouse moved meanwhile moves the real pointer away until the next remote motion puts it back. The kernel drops an
absolute value that repeats the last one, so an entry at the coordinates reported last is sent as a one-unit step aside and
back. Capture through the InputCapture portal is designed and not built.

**Keys.** Linux uses the PC layout and evdev key codes (`EVDEV_HID_TABLE` in `seam-proto/src/keymap.rs`; an X keycode is the evdev
code plus 8). A Linux computer maps modifiers like Windows.

**Identity on the wire.** `Os` in `HostInfo` and in the signed member list has two values that every released version decodes;
a third would make 0.8.0 to 0.8.5 drop the connection. A Linux computer therefore sends `Os::Windows` and, when a link comes up,
one `Motion` with epoch 0 and sequence 0 (ignored by every version) whose deltas say "platform: Linux"
(`platform_beacon` in `seam-core/src/focus.rs`). 0.8.6 and newer show the Linux icon from it; nothing else depends on it.

**Clipboard (`seam-clipboard/src/x11.rs`, `x11_formats.rs`).** The X `CLIPBOARD` selection, owned and read by one worker thread
with a hidden window: XFIXES tells it when the owner changes, `INCR` carries anything over 128 KiB in both directions. Targets:
UTF-8 text, `text/html`, `image/png`, and for files `text/uri-list` plus `x-special/gnome-copied-files`. Nothing over 32 MiB is
read, with or without `INCR`. A notice that the owner changed is checked against who owns the selection now, so a late notice
about an earlier owner does not make Seam forget what it offers. In a Wayland session the same code runs against XWayland.
Whether a compositor then shares its clipboard with a client that has no focused window is **not verified on any desktop**:
Mutter is documented to mirror it, KWin is documented not to. KDE and wlroots Wayland sessions need the data-control protocol,
which is not built. Files use the eager fallback (`offer_files` is the default): they are fetched when copied on the other
computer, up to the file size limit, and then offered as paths in `Downloads/Seam`.

**Audio (`seam-audio/src/capture_linux.rs`, `playback/linux.rs`).** One pure-Rust client of the PulseAudio protocol, which
PipeWire serves too. Capture records `<default sink>.monitor` and follows the default sink. Playout is a playback stream on the
default output with a 20 ms target, fed by the same FIFO and reader (`timed_output_reader`) as the `cpal` stream elsewhere.
Both connect again when the sound server was restarted, and no question to the server is waited on for more than 3 s
(`seam-audio/src/pulse.rs`). A capture stream is ended without waiting for the server, so it delivers through a switch
(`Tap`) that is turned off under the callback's lock first: after `stop()` nothing more arrives.
Linux is built without `cpal`, so the program does not link ALSA.
A sending Linux computer cannot mute its own speakers (`local_mute_unsupported`).

**App.** Tray through `libayatana-appindicator` (a GNOME without the AppIndicator extension shows none: start Seam again to get
the window back). Autostart is a `.desktop` file in `~/.config/autostart`. The owner's Space password is an item in the desktop
keyring (`seam-daemon/src/password_vault/secret_service.rs`, Secret Service over `zbus`), or memory only when there is no keyring.
Packages: AppImage, `.deb` and `.rpm` from `tauri.linux.conf.json`. A beta is `X.Y.Z~beta.N` for both package managers, so that
the release after it is an upgrade (`scripts/linux-deb-version.sh` rewrites the `.deb`; the bundler writes the `.rpm` that way).
Only the AppImage updates itself: the updater replaces the file. A copy installed from a `.deb` or `.rpm` announces the new
version and installs nothing (`installs_its_own_updates` in `updater.rs`); the person installs the new package. A release whose
Linux build failed is published for Windows and macOS with manifests that have no Linux entries (`--linux auto`).

## Testing approach
`seam-core` is deterministic and gets exhaustive unit tests. `Engine::start_with_backend` accepts mock devices, so two or three real engines can run
over loopback inside one test (`seam-daemon/src/lib.rs`, `src/tests/`, `tests/clipboard_e2e.rs`). Audio latency is replayed with virtual clocks in
`seam-audio/src/playback/latency.rs`.
The Linux backends are tested against real counterparts that CI starts for the job (an X server, a Wayland compositor, uinput
with libinput reading, a sound server with a null sink that is also restarted under the test, a keyring), and against stand-ins
on a private session bus for what a runner does not have (a login manager that announces sleep and lock, a keyring that never
answers a prompt). Each such test runs only when its environment variable names the counterpart, so none can touch a
developer's desktop. The `Linux package` workflow installs, upgrades and removes the packages for real, on Ubuntu with apt and
in a Fedora container with dnf.
The connection fault matrix (`seam-daemon/src/tests/connection_matrix.rs` over the relay in `tests/fault_link.rs`, Windows only) runs
two or three engines with the product's timing through 41 scripted network faults with a scripted user, and checks reconnection, every
key and button, the cursor, the focus and what is left behind.

## Local beta.7 candidate - Windows update refusals

The updater remembers the refused version and policy code locally. A repeated
offer of that version can expose blockedKnown to the page after a visible
refusal. Background checks continue so a newer offer can supersede the refusal.
The retry action checks for active sharing before installation. A failed settings
write can lose the reminder across restarts. The refusal cannot change Windows
policy or help an older installed build start an installer that Windows blocks.

## Beta.7 input recovery

Emergency return schedules release of held remote keys and buttons even when
focus is already local. A full injection queue registers a pending send in
FIFO order without blocking the capture hook. ReceiverTracker keeps the local
and forwarded holds separate from cumulative motion. Direct and relayed paths
can have different destinations. A relay sends each release without waiting for another
path, which could itself be waiting. Overlapping sources forwarded to a single
destination can still cause duplicate presses or an early release. Losing a destination retires its routes. Only a tracked
release can complete at the relay limit. No protocol field changed. A late
release after a fresh press on the same path has no separate press identifier.
