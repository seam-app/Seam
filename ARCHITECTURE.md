# Architecture (0.8.4, protocol 8)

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
With Combine devices off only travel that goes back to the computer that made it is carried, and that computer accepts motion from the host
that granted it the cursor for two seconds (`note_grant_sender`, `accepts_handoff_motion`).

A crossing made with a computer's own device works the same way (0.8.3): the border stops the cursor part of the way through the crossing
move, and `on_local_move_at` sends the rest (`blocked_remainder` against the previous cursor position) as the first sample of its motion
stream for the new epoch, over TCP right behind the grant. Later samples go over UDP as usual; motion is cumulative, so either order works.

**Early motion.** UDP motion can reach the new focus host before the TCP grant that starts its epoch. Such a sample is not dropped: the
receiver keeps the newest one per peer for 500 ms (`ReceiverTracker::hold_early_motion`) and applies it right after the grant is placed
(`take_early_motion`), through the normal path, so the sender's permission is checked then.

**Placement.** The hidden cursor is parked at the centre of a display while grabbed (macOS: the display the cursor is on, see
`park_display_center`). A late park must never overwrite the entry warp:
on release the platform orders in-flight parks first, and grab generations invalidate stale ones. Any new code that moves the
real cursor must respect that ordering.

**The park warp and the next report.** A park is a warp, and the first device report after a warp can carry the warp's displacement on
top of the hand's motion. On macOS `seam_platform::warp::ParkWarpFilter` remembers the displacement at warp time and subtracts it from
the first report that contains it; it tells "displacement plus hand" from "hand only" by the hand's motion just before the grab, so it
works at any speed and also when the system adds nothing. Behind it the focus session has one more check
(`FocusSession::without_reverse_lunge`): the first report after this computer's own device took the cursor across a border may not go
back towards that border by 120 units or more and further than the crossing move reached beyond it.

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
  From the third stall of 50 ms or more in a row (each within 2 s of the previous one) it stops catching up: each bunch is released over the
  time its stall lasted and the motion behind it keeps its own spacing, so the pointer moves evenly, as late as the longest stall and never
  more than 60 ms (`STEADY_DELAY`; a longer stall shows as a freeze of the difference). 300 ms after the last stall the queue catches up
  again. `SEAM_MOTION_STEADY=off` keeps catching up after every stall; a number from 20 to 80 sets the limit in milliseconds.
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
- macOS only (type-checked, never run): sockets also declare their kind of traffic with `SO_NET_SERVICE_TYPE` (`qos::ServiceType`: voice for
  UDP input, signaling for control, responsive audio/video for audio, nothing for bulk), which is what macOS uses to pick the Wi-Fi access
  category. `SEAM_SERVICE_TYPE=off` skips it. Seam's mDNS daemon is kept off the peer-to-peer interfaces `awdl0` and `llw0`.
- Full mesh. Pings every 250 ms, a peer times out after 4 s without any traffic. Saved addresses are redialled in the background; an address that does not answer is reported as `DialError { unreachable: true }` and the engine stays quiet about it.
- Bulk traffic is paced against measured delay so that it does not disturb input. The first file chunk is 32 KiB (`FIRST_CHUNK`), so that data starts early.
- Link diagnostics: once a second, per connected peer, a row of numbers goes to `link-quality.tsv` in the config directory (round trip, one-way keepalive offset, packets, loss, drops, how late the UDP, net and control loops woke, queue waits, bytes per channel, motion held for replay; no names or addresses). Hot paths only update atomics in `seam-net/src/stats.rs`; a tick on the control runtime drains them and the `seam-link-log` thread writes (`seam-daemon/src/link_diagnostics.rs`). One rotation at 4 MiB, and one when a new version changes the columns. The same tick feeds `LinkStability`: a link with 8 or more seconds holding a heartbeat over 50 ms within two minutes is reported as `linkHint` on that peer in the snapshot (`peerUnstable` when another link of this computer is calm, `localUnstable` when all of its links burst together, `unstable` otherwise), and the connection popover shows one line for it.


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
  (up to 130 ms, below the 200 ms deadline) from the third network stall or delay jump in a row, each within 2 s of the previous one (or while the reserve of the episode is still held, which is 3 s), draining back to 40 ms once the link settles.
  The reserve covers the largest stall of the last 2 to 4 s, and whatever it no longer needs is spliced out at once.
- Output: `cpal` on the default device. On macOS the stream asks for 10 ms callbacks (`rate / 100` frames) so that device requests line up with
  the 10 ms mixer frames; if the device refuses, it keeps its own size (normally 512 frames). WASAPI shared mode already uses 10 ms periods.
- Delay statistics without any audio content are written once a second to `audio-delay.tsv` in the config directory.

## Threads that matter
`seam-mac-capture` or the Windows hook thread (capture), `seam-net-io` (TCP), `seam-udp-tx` and `seam-udp-rx`, `seam-inject` (all injection and
focus effects), `seam-bulk-io` (files, low priority), `seam-audio-tx`, `seam-audio-rx` and `seam-audio-play`, plus clipboard watchers, the two log
writers (`seam-link-log`, `seam-overlay-log`) and, on Windows once needed, `seam-pointer-overlay`. Keep disk, logging and locks off the first five.

## App and UI
**Updates (0.8).** `app/src-tauri/src/updater.rs` wraps `tauri-plugin-updater`: it checks the update manifest (`latest-v2.json`) in the latest GitHub release of the public repository at start and about every
six hours, installs only a strictly newer, signed version from allowlisted GitHub hosts, and stops the engine through the normal shutdown path before restarting.
State reaches the UI as `snapshot.update`; commands are `check_update`, `install_update` and `set_update_channel`; `ui/update.js` renders it. Releases are built by
`.github/workflows/release.yml` on a `v*` tag.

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
Closing the window leaves the app in the tray. UI states can be built against `app/src-tauri/src/mock-space.json` with the `mock-engine` feature.


## Testing approach
`seam-core` is deterministic and gets exhaustive unit tests. `Engine::start_with_backend` accepts mock devices, so two or three real engines can run
over loopback inside one test (`seam-daemon/src/lib.rs`, `src/tests/`, `tests/clipboard_e2e.rs`). Audio latency is replayed with virtual clocks in
`seam-audio/src/playback/latency.rs`.
