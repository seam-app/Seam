# Architecture (0.8.2, protocol 8)

How the current code works.


## Map
```
ui/                    index.html, style.css, app.js, arrange.js, audio.js, connection.js (no bundler)
app/src-tauri/         Tauri shell: tray, window, autostart. bridge.rs exposes Engine as commands and the `snapshot` event
crates/seam-daemon/    Engine: glues everything together. Also the headless `seam-cli`
crates/seam-core/      Pure logic: layout geometry, edge crossing, focus state machine, availability. No OS, no async
crates/seam-proto/     Wire messages, framing, HID key maps
crates/seam-net/       Discovery, membership, encrypted TCP, UDP lanes, bulk lane, link statistics
crates/seam-platform/  Displays / Capture / Inject traits with Windows and macOS backends
crates/seam-clipboard/ Clipboard backends, formats, lazy file promises, safe file names
crates/seam-audio/     Capture, Opus, jitter buffer, mixer, playback, and the simulated latency bench
```
Dependencies point downwards: app → daemon → net / platform / clipboard / audio / core → proto.

| To change | Start in |
|---|---|
| Who owns the cursor, crossing rules | `seam-core/src/focus.rs`, then `seam-daemon/src/engine.rs` |
| Sleep, lock, wake | `seam-core/src/availability.rs`, `seam-daemon/src/engine/availability.rs`, `seam-platform/src/{windows.rs,macos/power.rs}` |
| Monitor geometry, snapping | `seam-core/src/layout.rs`. Remembered layouts: `layout/topology.rs`, `engine/profiles.rs` |
| Hooks and cursor hiding | `seam-platform/src/{windows,macos}/capture.rs`, `windows/cursor.rs` |
| Pointer drawn by Seam on a computer without a mouse | `seam-platform/src/windows/overlay.rs`, `sync_pointer_overlay` in `seam-daemon/src/engine.rs` |
| Injection | `seam-platform/src/{windows,macos}/inject.rs` |
| Motion pacing, replay protection | `seam-net/src/udp.rs` |
| How late or bunched motion is applied on the controlled computer | `seam-daemon/src/engine/motion_replay.rs`, `inject_thread_loop` in `engine.rs` |
| Connecting, heartbeat, reconnect | `seam-net/src/node.rs`, `discovery.rs` |
| Security and joining | `seam-net/src/{membership,secret,transport}.rs`, `seam-daemon/src/space.rs` |
| Clipboard and files | `seam-daemon/src/clipboard.rs`, `clipboard/file_offer.rs`, `seam-net/src/bulk.rs` |
| Audio | `seam-daemon/src/audio.rs`, `seam-audio/src/{capture,deadlines,jitter,mixer,playback}.rs` |

## Coordinates
Everything between crates uses logical units: DIP on Windows, Quartz points on macOS, origin at the primary display.
The `Layout` places every display, keyed by `(host_id, display_id)`, on one integer canvas. Crossings map 1:1 in those units.
By default a host's displays move as one block (`lock_arrangement`). When unlocked, Apply also rewrites that computer's OS arrangement.
Saved layouts are kept per set of connected displays, so plugging or unplugging one restores the layout last applied for that set.

## Focus: one cursor in the Space
- `FocusState` has a **focus host** (where the cursor is), a **driver** (whose pointing device brought it there) and an epoch.
- The focus host decides crossings, from its real cursor position. Other hosts hide and hold their own cursor ("grab") and forward input.
- `FocusGrant` hands focus over with exact entry coordinates. `Focus` replicates it. `FocusTake` asks for it back. `ReleaseAll` lifts held input.
  Higher epoch wins, with the host ID as tie-break.
- The driver's keyboard always follows the cursor. With **Combine devices** on, every device in the Space acts on the focus host.
  With it off, deliberate input on another computer (a non-modifier key, a click, or at least 6 px within 200 ms) takes focus home.
- **Device call (0.8).** With Combine devices on, a click on a computer with its own pointing device sends `FocusTake` for itself at the
  current epoch (after claiming focus if it is not the agreed focus host). An unlocked `independent` peer then rejoins and grabs. A computer
  at its lock screen, asleep or blocked ignores the call. 0.7 peers ignore it too.
- **Emergency release (0.8).** After `Ctrl+Alt+Shift+Esc` no message from another computer (`Focus`, `FocusGrant`, device call) can grab this
  computer again. Only a local edge crossing or a local click with Combine devices on ends that state. The hotkey works in every state.
- A 4-unit corner dead zone, a reverse-crossing cooldown and inward clearance prevent accidental bounces.
- `FocusSession::independent`: after sleep, lock, unlock or a restart, a computer's own devices stay on that computer until a
  deliberate edge crossing. A grant or focus message from another computer does not clear it. A device call does.

**Availability.** Each host reports whether it can accept input, with a serial number and a "fence", the last invalidated focus epoch.
If the focus host sleeps, the awake side takes focus back without needing a reply. Input workers also renew a lease: seven seconds without
a report makes a peer unavailable even when its socket is alive. A locked Mac with its screen on can still be driven by peers.
A locked Windows host cannot, because its secure desktop refuses injected input.

**Hand-off carry.** When the focus host gives the cursor back to the computer that drives it, the driver keeps sending motion for the old
epoch until the grant arrives. The old focus host does not drop it: for one second (`HANDOFF_CARRY_WINDOW_MS`) it adds that travel, and the
part of the crossing move the edge cut off (`blocked_remainder`), to its own cumulative motion for the new epoch and sends it over TCP
(`ReceiverTracker::begin_handoff` / `carry_handoff_motion`, `FocusSession::carry_handoff_motion`, `handle_remote_motion` in `engine.rs`).
Only with Combine devices on, where every device may move the focus host's cursor.

**Placement.** The hidden cursor is parked near the centre of a display while grabbed. A late park must never overwrite the entry warp:
on release the platform orders in-flight parks first, and grab generations invalidate stale ones. Any new code that moves the
real cursor must respect that ordering.

**Pointer overlay.** Windows draws no pointer when no pointing device is attached, and injected motion does not bring it back. The engine calls
`Inject::set_pointer_overlay_armed(true)` while this computer holds the cursor, is not blocked and has a connected peer, and `false` otherwise
(`sync_pointer_overlay`: on focus transitions, in the periodic safety loop, on shutdown; never per motion event). While armed, the Windows backend's
`seam-pointer-overlay` thread polls the OS cursor state (every 500 ms while Windows draws its own pointer, every 4 ms while it draws ours and the
cursor moves) and shows the current cursor image in a click-through, topmost layered window only when Windows shows no pointer because no mouse is
present. It changes no system setting, so there is nothing to restore after a crash: the window dies with the process. macOS needs none of this.
The window is excluded from Aero Peek, and a resting pointer is raised again when a visible window above it overlaps (`RaisePolicy`, with a
back-off). Surfaces Windows keeps in a higher band (Start menu and similar) still cover it.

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
- Injected events are tagged with `SEAM_MAGIC`, so capture ignores our own events.
- Keys are USB HID usages. `ModifierLayout` converts between operating systems: positional (default), Ctrl/Cmd swap, or none.
- `ScrollEvent` keeps the device class and gesture phases, so a mouse looks like a mouse and a trackpad like a trackpad.

## Network
| Lane | Transport | Contents |
|---|---|---|
| Control | TCP 24800, Noise `XXpsk3` (X25519, ChaCha20-Poly1305, BLAKE2s), postcard frames up to 64 KiB | Focus, keys, layout, options, availability, offers |
| Input | UDP 24800, ChaCha20-Poly1305, 1024-packet replay window, DSCP EF | Pointer motion. Falls back to TCP if UDP is blocked |
| Audio | Same UDP session keys, separate nonces, replay window and send socket, DSCP AF41 | Opus frames, timing reports |
| Bulk | Separate TCP listener, normally 24801, own Noise session, static key pinning and per-peer token, DSCP CS1 | Clipboard payloads and files |

- Discovery uses mDNS `_seam._tcp.local.` (UDP 5353). Connecting by IP is the fallback.
- `SEAM_DSCP=off` leaves every socket unmarked (a hardware experiment switch).
- Full mesh. Pings every 250 ms, a peer times out after 4 s without any traffic. Saved addresses are redialled in the background; an address that does not answer is reported as `DialError { unreachable: true }` and the engine stays quiet about it.
- Bulk traffic is paced against measured delay so that it does not disturb input. The first file chunk is 32 KiB (`FIRST_CHUNK`), so that data starts early.
- Link diagnostics: once a second, per connected peer, a row of numbers goes to `link-quality.tsv` in the config directory (round trip, one-way keepalive offset, packets, loss, drops, how late the UDP, net and control loops woke, queue waits, bytes per channel, motion held for replay; no names or addresses). Hot paths only update atomics in `seam-net/src/stats.rs`; a tick on the control runtime drains them and the `seam-link-log` thread writes (`seam-daemon/src/link_diagnostics.rs`). One rotation at 4 MiB, and one when a new version changes the columns.

**Security.** Each install has X25519 and Ed25519 identities. Joining needs the code plus the optional password, turned into a 32-byte `join_psk` with Argon2id.
On `CONN_MODE_JOIN` (`0x02`), the joiner and Space owner first run a 2-message asymmetric SPAKE2 (`Ed25519Group`) prelude over `join_psk` (with explicit role identities `seam-join-initiator-v8` / `seam-join-owner-v8`), then derive the Noise `XXpsk3` PSK via `SHA-256("seam-join-noise-psk-v8\0" || spake2_key)`. Non-owners and join-backed-off owners close `CONN_MODE_JOIN` immediately after the mode byte before reading or sending any PAKE bytes.
Membership is a `SpaceState` signed by the Space owner, who can close joining and remove members. Removing a member closes joining and puts its static key on an owner-side denylist; turning joining back on clears that list. Members then use `CONN_MODE_MEMBER` (`0x01`) with a shared `member_psk` directly in Noise `XXpsk3`.

**Joining and its failures.** `join_space_with_candidates` (`seam-net/src/membership.rs`) dials every candidate as soon as it is known: computers whose mDNS record carries the tag of the typed code, and addresses typed by the user. Connections to one computer's addresses race 250 ms apart and the handshake runs once. An admission, or an encrypted reply from the owner, returns at once. After any other failure the joiner listens for more candidates until 1.5 s from the start (at most the 4 s discovery window), then reports a `JoinError`. The reason is worked out on the joiner alone; the owner sends nothing beyond the 0.8 protocol: a computer advertising the code rejected the handshake (`wrongPassword`), a typed address did (`wrongCredentials`), nothing advertises the code (`spaceNotFound`), the owner closed before the handshake because its rate limit is active (`tooManyAttempts`), no connection (`unreachable`), `joinsClosed`, `versionMismatch`. `Engine::cancel_join` ends a running join.


**Protocol history:** 2 = 0.1, 3 = 0.2, 4 = 0.3, 5 = 0.4, 6 = 0.5, 7 = 0.6 and 0.7, 8 = 0.8 (SPAKE2 join prelude). `Message` in `seam-proto/src/types.rs` is append-only.

## Clipboard and files
Text, HTML and PNG up to 32 MiB are pushed over the bulk lane when focus moves. For files, copying only publishes a list of names and sizes.
The data moves when the other side pastes. Selections up to 32 MiB may be prefetched when focus arrives.
- Windows offers OLE virtual files with a delayed `CF_HDROP` fallback. macOS uses pasteboard file promises with a lazy file URL fallback.
- Every file is checked with BLAKE3 and its name is sanitised. Fallback files land in `Downloads/Seam`.
- Offers are ordered by a sequence number that every computer restarts from zero with the app. When a peer disconnects, its last offer is forgotten (and the applied-sequence floor, once no offer is left), so what it copies after a restart is accepted.
- A local file copy that cannot be offered (over the limit, too many files, unreadable) raises one `EngineEvent::Error` per copy; the message never names files.
- Content fingerprints and delivered IDs prevent echo loops. Do not weaken them.

## Audio
```
WASAPI loopback / Core Audio process tap → 10 ms frames → Opus + FEC → UDP → jitter buffer → mixer → device FIFO → cpal output
```
- One host in the Space is the output. The others send, and a sending Windows PC mutes its own speakers and restores them afterwards, also after a crash.
- `deadlines.rs`: every frame has an age limit measured from its capture time. The sender drops audio older than 40 ms relative to the
  learned device lag. The receiver expires audio 200 ms above the learned transit floor and re-anchors after about 0.75 s of sustained change.
  These two learned floors matter: absolute limits would silence devices that are simply slow.
- `jitter.rs`: keeps a 40 ms software buffer target on healthy links and after isolated stalls, and temporarily retains adaptive burst headroom
  (up to 130 ms, below the 200 ms deadline) from the third network stall or delay jump in a row, each within 2 s of the previous one, draining back to 40 ms once the link settles.
  The reserve covers the largest stall of the last 2 to 4 s, and whatever it no longer needs is spliced out at once.
- Output: `cpal` on the default device. On macOS the stream asks for 10 ms callbacks (`rate / 100` frames) so that device requests line up with
  the 10 ms mixer frames; if the device refuses, it keeps its own size (normally 512 frames). WASAPI shared mode already uses 10 ms periods.
- Delay statistics without any audio content are written once a second to `audio-delay.tsv` in the config directory.

## Threads that matter
`seam-mac-capture` or the Windows hook thread (capture), `seam-net-io` (TCP), `seam-udp-tx` and `seam-udp-rx`, `seam-inject` (all injection and
focus effects), `seam-bulk-io` (files, low priority), `seam-audio-tx`, `seam-audio-rx` and `seam-audio-play`, plus clipboard watchers and, on Windows once
needed, `seam-pointer-overlay`. Keep disk, logging and locks off the first five.

## App and UI
**Updates (0.8).** `app/src-tauri/src/updater.rs` wraps `tauri-plugin-updater`: it checks `latest.json` in the latest GitHub release of the public repository at start and about every
six hours, installs only a strictly newer, signed version from allowlisted GitHub hosts, and stops the engine through the normal shutdown path before restarting.
State reaches the UI as `snapshot.update`; commands are `check_update` and `install_update`; `ui/update.js` renders it. Releases are built by
`.github/workflows/release.yml` on a `v*` tag.

`Engine` exposes a JSON `Snapshot`. The app pushes it as a `snapshot` event, and `ui/` renders from it with no other state source.
A saved Space whose network failed to start at launch is reported as `snapshot.networkError`, because that happens before the app can subscribe to events.
A `config.json` that does not parse is a typed `ConfigDamaged` error: the app shows a native dialog with the path and exits, and never rewrites the file.
Closing the window leaves the app in the tray. UI states can be built against `app/src-tauri/src/mock-space.json` with the `mock-engine` feature.


## Testing approach
`seam-core` is deterministic and gets exhaustive unit tests. `Engine::start_with_backend` accepts mock devices, so two or three real engines can run
over loopback inside one test (`seam-daemon/src/lib.rs`, `src/tests/`, `tests/clipboard_e2e.rs`). Audio latency is replayed with virtual clocks in
`seam-audio/src/playback/latency.rs`.
