# Changelog

All computers in a Space should run the same version. A different protocol number means they must.

How each version is written (from 0.8.3 on). The part above `### Details` is what the GitHub release and the update
notice in the app show, so it must be readable in fifteen seconds:

- At most five bullets, one line each, in plain words, each starting with `Fixed:`, `New:` or `Better:`.
- Then one line on compatibility: which versions it works with, and whether every computer must update.
- No Markdown beyond the bullets (no bold, code or links): the app shows this text as it is.
- Everything else, with every number and caveat, goes under `### Details` in the same section.

## 0.8.6-beta.7 (unreleased, protocol 8)
- Fixed: Emergency return now releases remote keys and mouse buttons even when the cursor is already home.
- Better: Seam remembers when Windows policy blocks an update and lets you try again in Settings.
- Fixed: Retrying a failed download now warns you before interrupting active sharing.
- New: Save logs can help explain why the cursor went straight back after crossing to Windows or a Mac.

Works with 0.8.0 and newer. You can update one computer at a time. Only updated computers record the new details.

### Details
For a return and the first departure within a second, Seam records the local screen number, edge,
rough position along it, rounded movement and whether a mouse button was held. No button identities,
keys or typed text. On Mac, Seam counts large movements among the first five reports
before and the first five after an identifiable entry callback. The records stay on this computer. Save logs includes a filtered copy.

A retry applies only to the version shown. Changing the offer clears focus from the
install confirmation. Seam cannot override Windows policy. These changes take effect
after installing this build. The experimental Mac placement correction remains off.
This beta does not claim to resolve the reported jump or long Wi-Fi stalls.

## 0.8.6-beta.6 (2026-12-26, protocol 8)
- New: Seam says so when a computer has been on the slower connection for more than a few seconds, and in which direction.
- New: Seam records more numbers about the connection, such as long gaps and how long received movement waited on this computer.
- Better: Save logs includes these numbers and hides totals that could hint at typing.

This is a diagnosis release: it helps to find the cause of the lag and does not make the pointer faster. Movement works as in beta.5 (checked by simulation and by reading the code).
Two experiments are built in and switched off: SEAM_MOTION_SKIP and SEAM_DIAL_LAN.
If the pointer lags, please press Save logs on both computers right after it.
Works with 0.8.0 and newer, no protocol change. Update every computer: only updated ones record the extra numbers.

### Details
The logs keep numbers for the kind of connection and interface. Addresses, interface names, pointer positions and message contents stay out of the logs. This change measures local delay. By simulation and code reading, motion delivery and replay keep the order and timing of beta.5.
Motion timing excludes key, button and scroll checkpoints. A later reply clears older outstanding heartbeats in the diagnostic log. Save logs filters update errors by known kind. It hides sent and received packet totals and TCP control byte counts with `?` to protect typing activity. Local logs keep exact counts.
The local snapshot reports five seconds of TCP fallback in either direction. For incoming motion this is an estimate from the last UDP status sent to the other computer. Each indication clears after three seconds of recovery or when the link ends.
An experimental switch, off by default (`SEAM_DIAL_LAN=on`), lets a reconnect through a tunnel also try a local address that worked earlier in the same run. Tested on one computer only, never on a real link.
A second experimental switch, off by default (`SEAM_MOTION_SKIP=on` on the computer being controlled), can jump over movement that piled up during a long network hole when moving the pointer is slow there. Simulated only, with known faults: do not use it for everyday work.

## 0.8.6-beta.5 (2026-12-24, protocol 8)
- Better: on a Mac, takes back a change of beta.4 that may have disturbed the pointer while it moves on another computer.
- Fixed: with three computers, a fast move back across a Mac with two screens could lose part of the way.
- New: a Save logs button. Press it right after a glitch; it saves one file of numbers to Downloads and sends nothing anywhere.

Still open: after a sharp move back to a Mac the pointer can stand still at the border until the finger stops.
Tested by machine only, not yet on real computers. Please press Save logs if the pointer still glitches.
Works with 0.8.0 and newer. Every computer should update to get all the fixes.

### Details
Only what is new since 0.8.6-beta.4. The full list for 0.8.6, with details, is further down.
- On a Mac, macOS may hold the pointer still for a quarter of a second after Seam moves it. Beta.4 switched that off for good. Now it is off only when the pointer comes home; at all other times it works as before beta.4. In simulation the beta.4 setting parked the hidden pointer more often and could push the pointer back over the border; whether that is what was seen on real computers is not proven.
- A fast move that crossed both screens of a Mac in one step lost its last part on the third computer. It is kept now (simulated). A move that arrives late is still shown in one step.
- A short pause of the hand, or a move from one computer to another, is less often taken for a dropout of the network. Many pauses still are, above all with a Mac as the sender, and the pointer can then still run about 60 ms late for seconds. A stronger rule is built in but off, because it made some weak links slightly less even in simulation (SEAM_MOTION_RESTS=round9 on the computer being controlled).
- Save logs (Settings, Diagnostics, and a button in the side bar) writes one text file to Downloads, Seam-logs: numbers, times and fixed words only, at most 16 MB. No names, addresses, screen positions, keys or clipboard. Nothing is sent. Seam keeps at most 20 such files and never deletes one.
- A new small file, input-gauges.tsv, in the settings folder counts once a second how the pointer's reports arrive on a Mac and how far the pointer is moved in one step at a crossing. The connection log has six new columns about the send timer.
- In a low window the list of computers scrolls instead of pushing the buttons out.

## 0.8.6-beta.4 (2026-12-23, protocol 8)
- Better: an attempt to stop the pointer freezing at the border when it comes back to a Mac on a sharp move. Not proven yet.
- Fixed: the pointer could bounce straight back over the border it had just crossed.
- Fixed: when Windows refuses an update, Seam stays open and says why, instead of closing without a word.
- New: if an update did not install, Seam says so at the next start and offers a way out.

These changes were tested by machine only, not yet on real computers. Please report if the pointer still freezes.
Works with 0.8.0 and newer. Every computer should update to get all the fixes.

### Details
Only what is new since 0.8.6-beta.3. The full list for 0.8.6, with details, is further down.
- On a Mac, Seam keeps a small file, cursor-return.tsv, in its settings folder: one row of numbers for each time the pointer comes home. It holds no positions, names or text, stays on the computer, and helps to find the cause if the pointer still freezes.

## 0.8.6-beta.3 (2026-12-22, protocol 8)
- Fixed: a sharp move from a Windows computer's mouse could throw the pointer half a screen too far on the other computer.
- Fixed: on a Mac, a sharp move to another computer and straight back could send the pointer the wrong way.
- Fixed: turning off "Allow new computers" and removing a computer now take effect at once.
- Fixed: a password copied from a password manager keeps its private mark on the other computer.

These fixes were tested by machine only, not yet on real computers.
Works with 0.8.0 and newer. Every computer should update to get all the fixes.

### Details
Only what is new since 0.8.6-beta.2. The full list for 0.8.6, with details, is in the next section.

## 0.8.6 (unreleased, protocol 8)
- New: Seam for Linux (AppImage, .deb, .rpm). Experimental: tested by machine only, not yet on a real Linux desktop.
- New: clipboard history. Get back any of the last 20 things you copied. Off until you turn it on in Settings.
- New: jump keys (Ctrl+Alt+Shift+1, 2, 3), Stay here for one computer, and an optional glow where the pointer arrives.
- New: Mac and PC shortcuts translated "By meaning", so copy, paste and undo work from either keyboard.
- New: pointer speed, scroll speed and scroll direction for input from your other computers, set on each computer.
- Better: the pointer freezes and stutters far less while a Mac's Wi-Fi keeps dropping out, and Seam says when that is the cause.
- Fixed: lost travel on fast crossings, three-computer faults, and a letter that kept repeating when the network stopped.
- Fixed: the pointer could vanish everywhere after the emergency release (Ctrl+Alt+Shift+Esc); computers now always agree who has it.

Works with 0.8.0 to 0.8.5; computers can update one at a time. Each fix and Stay here need the new version on the computers they involve.

### Details
The summary above groups these, as they were written when each was added:
- Attempt, unmeasured: on a Mac, the pointer could stand still at the border when it came back from another computer on a sharp move. The cause is not proven. Seam now clears the quarter second in which macOS may ignore the hand after a pointer warp, and if the pointer still does not follow the hand right after it comes home, Seam moves it itself for up to two seconds.
- Fixed (simulated): the pointer could bounce straight back over the border it had just crossed.
- Fixed: on a Windows computer where Smart App Control (or other security software) refuses the Seam installer, an update made Seam disappear without a word and the old version came back. Seam now asks Windows first. If Windows refuses, Seam stays open and working, and says that Windows did not allow the installer and why. Seam does not go around the refusal: until Seam's installer is signed, such a computer stays on its version. Not yet tested on a real computer.
- Better: when an update closes Seam and the old version is still there afterwards, Seam says so at the next start and offers to try again or to open the download page. Each update attempt is written to update-log.tsv in the settings folder (versions and error numbers only). Not yet tested on a real computer.
- Fixed: turning off "Allow new computers" and removing a computer now take effect on the network at once. Before, they waited for the settings file to be saved: a computer could still join in that moment, and if the file could not be saved, joining stayed open or the removed computer stayed in while the app showed otherwise. If turning joining on cannot be saved, it stays off and the app says so.
- New: "By meaning" in Settings → Input. Shortcuts from a Mac keyboard do on a PC what they do on the Mac, and the other way round (copy, paste, switching apps, moving by words). Off unless you choose it; set it on the computer you control.
- New: Seam for Linux (64-bit Intel and AMD) as an AppImage, a .deb and an .rpm. Experimental: so far it was tested by machine only, never on a real Linux desktop. It is built for X11 sessions; in a Wayland session the other computers can control it, and it does not control them yet.
- Better: when the Mac's Wi-Fi keeps dropping out for a moment (AirDrop, Handoff, AirPlay nearby), the pointer freezes about a third as often and no longer runs late by mistake.
- Fixed: a fast move to another computer and straight back could lose part of the way on a slow connection.
- Fixed: with a mouse on a Windows computer, a sharp move to another computer could throw the pointer half a screen too far, and a sharp move back could leave it in the middle of the Windows screen. Tested by machine only, not on a real mouse.
- Fixed: with a Mac's mouse or trackpad, moving sharply to another computer and at once sharply back could send the pointer the other way, half a screen into the other computer. Tested by machine only; whether this is the jump seen on real computers is not confirmed yet.
- Fixed: with three computers and "Combine devices" off, the cursor could arrive short on the third computer.
- Fixed: with three computers, a lost connection between two of them could stop the pointer and keys between the other two.
- Fixed: when the network stopped while a letter was down, it could keep repeating on the other computer for up to four seconds; and keys typed into a dead connection are no longer replayed later.
- Fixed: after the emergency release (Ctrl+Alt+Shift+Esc) or several sleeps and wakes, the pointer could vanish when sent to another computer; the computers now always agree again within seconds.
- Fixed: a computer that was locked or went to sleep right after Seam started could not be reached after it was unlocked, until it was locked once more.
- New: when a Mac's Wi-Fi is the cause of a stuttering pointer, that computer's connection details say so and list what helps.
- Better: after a pause of the hand, the first movement no longer stutters while the Mac's Wi-Fi keeps dropping out, and the pointer catches up sooner and without a leap once the Wi-Fi is fine again.
- New: jump keys. Ctrl+Alt+Shift+1, 2, 3 take the pointer and keyboard straight to that computer; ] and [ go to the next and previous one, ` goes back. Change them in Settings.
- New: Stay here. A switch in Settings and the tray (or Ctrl+Alt+Shift+0) keeps the pointer on the computer it is on, so screen edges stop switching computers.
- New: clipboard history. Turn it on in Settings, Clipboard, on each computer where you want it: a Clipboard tab then lists the last 20 texts and images that computer's clipboard held, its own and those from your other computers. Choose one to put it back, then paste. Ctrl+Alt+Shift+\ opens it. Kept in memory only, for up to 8 hours; what a password manager marks as private, and files, are never in it.
- New: Show where the pointer arrives. A brief glow on the screen the pointer comes to, and a short note on the screen when a Seam shortcut can't work. Windows and Mac, off by default: Settings → Input, on each computer that should show it.
- New: pointer speed, scroll speed and scroll direction for input from other computers, in Settings on each computer. Its own mouse is never changed, and with the defaults nothing changes.
- Fixed: a password copied from a password manager arrived on the other computer without its "do not record" mark, so that computer's clipboard history could keep it. The mark now arrives with it.

Compatibility in full: works with 0.8.0 to 0.8.5. The crossing fix needs the new version on both computers of a crossing, and the three-computer fix on all three; with an older one they behave as before. Jump keys work from an updated computer; Stay here needs the update on the computer it holds the pointer on. The clipboard history does not list what comes from a computer with an older version. A password keeps its "do not record" mark only on a receiving computer with the new version.

- **Speed and direction of other computers' mice (2026-12-17, simulated and type-checked only; no real mouse, wheel or touchpad
  has moved through it).** Settings → Input from other computers: pointer speed and scroll speed from 25 % to 300 %, "Reverse
  mouse wheel" and "Reverse touchpad scrolling". `options.feel`, kept on the computer it applies to and never sent, so it works
  with every peer from 0.8.0 on and only the controlled computer needs the new version. The speed is applied as the last step
  before the system, and what a screen edge cuts off a movement goes back to the sender's units before it is handed on, so
  crossings stay exact with different speeds on each side. Fractions of a wheel step are kept while a speed is set.

- **Shortcuts that mean the same thing (2026-12-14, simulated and type-checked only; no real keyboard, Windows input or Mac has run it).**
  A fourth choice next to the Space's modifier layouts, but a local one: `options.shortcutTranslation` of the computer that is
  controlled, default off, never sent. Keys that arrive there from a computer of the other kind are translated: modifiers by fixed
  rules (Command ⇄ Ctrl, Option ⇄ Alt, the Windows key is the Mac's Control), and 62 chords by a table with sources (app switcher,
  words and lines, Home/End, quit, lock, screenshots, Spotlight/Start and more). Typing is not touched: AltGr chords and
  Option/Shift with a typing key are never shortcuts. Deliberately not translated: Ctrl+Alt+Del, F-keys on their own, deleting
  files, Command+Backspace, and a few Ctrl chords from a PC keyboard that would quit, log out or take a screenshot as Command; the app
  lists them under "See the shortcuts". Locking a Windows PC from a Mac keyboard calls the system (`LockWorkStation`), because
  Windows reserves Win+L. No wire change: a 0.8.5 peer sees nothing, and with the option off the injected keys are the same as
  before (tested). Key latency on the clean link is unchanged: keys scenario, 8 interleaved rounds, median of the runs (range of the runs): the 0.8.5 base binary p50 450 µs (163 to 703), the same binary again 380 (155 to 635), the branch with the option off 256 (168 to 543), the branch translating every key 298 (204 to 709); p99 664 / 720 / 721 / 739 µs. One binary differs from itself by more than the binaries differ from each other, so the bench shows no cost; buttons, scroll and motion likewise. The translator alone costs 28 to 54 ns per key event (release build, `translator_cost_per_key`), plus one uncontended lock per key and one more for a modifier press.

- **Jump keys and Stay here (2026-12-14, simulated and type-checked only; nothing was pressed on a real keyboard).** No new wire
  message. Seam's own shortcuts, set per computer in Settings: Ctrl+Alt+Shift+1 to 9 go to a computer, ] and [ to the next and
  previous one, ` back, 0 turns Stay here on or off. A jump is refused with a short message in the Seam window when the computer
  is asleep, locked out, disconnected or a mouse button is down. A jump or anything else that moves the pointer to another
  computer ends Stay here; it is not kept over a restart. With a computer on 0.8.5: a jump to it works and lands in the middle
  of its main display; it has no jump keys itself and cannot be set to Stay here. These shortcuts are taken on the keyboard
  they are pressed on and never reach "By meaning" on another computer. The emergency release Ctrl+Alt+Shift+Esc always comes
  first.
- **Clipboard history (2026-12-17, simulated and type-checked only; no real clipboard or password manager was used).** A local
  option, `options.clipboardHistory`, default off. Each computer keeps what its own clipboard held: 20 items, 64 MiB together,
  16 MiB each (a larger one is listed but cannot be put back), 8 hours, in memory only. Turning it off, quitting or leaving the
  Space erases it. Not kept: files; content marked as private (on Windows `ExcludeClipboardContentFromMonitorProcessing`,
  `Clipboard Viewer Ignore`, `CanIncludeInClipboardHistory` = 0; on macOS the nspasteboard.org types; on Linux KDE's password
  hint); and everything from a computer with an older Seam, which cannot say whether it was marked. Marked content is still
  shared between computers as before, and arrives with its mark (next entry). An item that is put back is shared like any new copy.
  Seam does not paste for you. No protocol change.
- **A private copy keeps its mark on the other computer (2026-12-20, simulated with mock clipboards; the three system writers
  are type-checked and their format lists unit-tested; no real clipboard, password manager, Win+V or clipboard manager was
  used).** What a password manager marks as "do not record" was shared with the other computers and written to their clipboards
  without the mark, so the system's own history there could record it. The mark now travels with the item, as the name of the
  transfer ("Private text"), which older versions only show: no protocol change, and a computer on 0.8.5 or 0.8.6-beta.2
  receives the item as before, without the mark. A receiving computer with this version writes it with its own system's marks.
  Windows: `ExcludeClipboardContentFromMonitorProcessing`, `Clipboard Viewer Ignore`, `CanIncludeInClipboardHistory` = 0 and
  `CanUploadToCloudClipboard` = 0, which keep it out of Win+V and the cloud clipboard. macOS: `org.nspasteboard.ConcealedType`,
  which clipboard managers honour. Linux (X11): KDE's password hint, which Klipper and the managers that follow it honour;
  X11 has no mark that every desktop honours, so other clipboard managers there still record it. This works whether or not the
  clipboard history is on. When the same text is copied again from a password manager after it was already shared, it is
  shared again with the mark; what the other system recorded in between stays recorded. Content from a computer with 0.8.5 or
  older says nothing about a mark and is written as before. Files carry no mark.
- **Show where the pointer arrives (2026-12-17, simulated; on Windows one glow was shown on a real screen for under a second; the
  Mac part is type-checked only).** After a crossing the edge the pointer came through glows softly; after a jump a thin ring stands around
  the pointer. It fades by itself in 0.7 seconds. A jump key that cannot work says why on the screen of the computer with the
  keyboard ("Studio Mac is asleep"), and Stay here says that it is on or off. A local option of each computer, off by default,
  nothing on the wire: the other computers may run 0.8.0 to 0.8.5. The window takes no focus, clicks or keys and does not exist
  while nothing is shown; it is drawn on a thread of its own that no input waits for. Not on Linux yet. Programs in exclusive
  full screen on Windows cover it.

**Linux.** Experimental. None of it has run on a real Linux desktop: it was built and tested on GitHub's Ubuntu runner, which
has no desktop and no person, against an X server, a Wayland compositor, the kernel's input devices, a sound server and a keyring
started for the test, and the packages were installed there and in a Fedora container. The table of what ran where is in the
project's state file. What changed for Windows and macOS: the interface knows a third system; a few shared files of the engine
gained Linux cases (their tests are unchanged and pass); the release publishes for Windows and macOS whether or not the Linux
build succeeds, and then says that it has no Linux packages.

- **X11 sessions** (Xfce, Cinnamon, MATE, KDE and GNOME when started on Xorg): pointer, keyboard, buttons and scroll in both
  directions, edge crossing, the hidden parked pointer, `Ctrl+Alt+Shift+Esc`. No privileges. Scroll arrives in whole wheel
  notches. Keys and buttons that Seam holds down for another computer are let go when Seam ends in any way, also when it is
  killed: a small second process does it (on the runner, about 6 ms after `kill -9`). Not covered: Seam and that process
  killed in the same instant; then the next start of Seam lets go.
- **Sleep, a locked screen, another session in front:** Seam lets go of everything it holds, as on Windows and macOS. It learns
  of them from `systemd-logind`; on a system without it, and with a screen locker that does not tell logind, it does not.
  Tested against a stand-in for logind only.
- **Wayland sessions:** the computer is controlled through two virtual input devices ("Seam virtual pointer", "Seam virtual
  keyboard"). They need a permission that is **off until you allow it**: with it, every program you run can type and click as
  you, not only Seam. The app and the install script say so and give the command; removing the package takes the permission
  away. The computer's own mouse and keyboard do not reach the other computers yet; the app says so. How GNOME, KDE and others
  place the virtual pointer on a desktop with several monitors or scaling is not verified.
- **Clipboard:** text, formatted text, images and files through the X clipboard, in an X11 session. In a GNOME Wayland session
  the same code may work through XWayland; that is not verified. On KDE and wlroots Wayland sessions the clipboard is not
  shared. Files are fetched when they are copied on the other computer, not when they are pasted.
- **Sound:** needs PipeWire (with its PulseAudio service, the default) or PulseAudio; Seam connects again when the sound server
  is restarted. A Linux computer that sends its sound keeps playing it on its own speakers too.
- **App:** tray icon (GNOME needs the AppIndicator extension, which Ubuntu ships), start at login, one instance, the Space password
  in the desktop keyring (or only until Seam exits when there is none). The AppImage updates itself. A copy installed from the
  .deb or .rpm says that a new version exists and does not install it: installing a package needs the administrator, and the
  way the updater would do that was not safe enough.
- **Install script:** installs nothing unless the download matches the checksum the release publishes; a release without one is
  refused. The packages carry no apt or rpm signature.
- **Compatibility:** protocol 8, no new message. A Linux computer announces itself as Windows to every version and adds a marker
  that only this version and newer read; 0.8.0 to 0.8.5 therefore work with it and show a Windows icon.
- **Not on Linux yet:** controlling other computers from a Wayland session, the clipboard on KDE and wlroots Wayland, muting the
  sender's speakers, files that are fetched only when pasted, arranging the system's monitors from Seam's map, ARM computers,
  Flatpak and Snap.

Stability of the pointer and keys on a weak network. Protocol 8, no new wire message. Everything below is simulated: crossing bench
(real engines on loopback, mock hosts), weak-link bench (virtual time), relay bench (real engines, shaped loopback). Nothing has run on
hardware. The shape of the weak link is measured (the owner's Mac, 2026-12-13): during a peer-to-peer Wi-Fi session (AWDL, 11 to 99 s,
13% of the time) the radio leaves twice per 0.52 s for 60 to 100 ms; nothing is lost.

- **Session playout.** Since 0.8.3 the controlled computer plays motion out evenly and up to 60 ms late while stalls recur, and catches
  up 300 ms after the last one. On the measured link that did little: stalls can only be seen while the hand moves, so after every pause
  the next movement started on time and froze at its first stall. Now the playout stays as late as it was for the whole session: for
  10 s after the last stall seen, or until motion has arrived evenly for 0.6 s (more than one cycle of the radio). A movement that starts
  inside a session starts 60 ms late and passes its stalls without standing still. The cost: inside a session all motion is 60 ms late
  (the limit the owner chose), where it used to be late for about half of it; a click flushes what the playout holds, as before, which
  now happens a little more often (jump frames). `SEAM_MOTION_EPISODE=0.8.5` restores the old behaviour; `SEAM_MOTION_STEADY` still sets
  the limit.
- **Pointer delay loop (2026-12-14, simulated).** Three further changes to the session playout, each with a switch. (1) The UDP keepalives a resting computer
  already sends (every 100 ms, with its clock) now tell the controlled computer that a session is on: two of them 40 ms late within
  a second start it before the hand moves. `awdl` with a hand that rests: frozen frames 343 → 160, jump frames 35 → 3
  (`SEAM_MOTION_IDLE=off`). (2) Ten punctual keepalives end a session that only keepalives showed. (3) A session ends after 0.45 s of
  even motion instead of 0.6 s, and the motion still held is shown 25% faster than the hand made it instead of three times as fast:
  the mean delay after a session falls from 29.5 to 23.6 ms (busy hand) and 44.3 to 41.2 ms (with rests), with fewer jump frames
  (`SEAM_MOTION_EXIT=off`). Clean, lossy, jittery and slow links are unchanged to the last digit. Costs: `bad-second` median 2.3 → 2.7 ms,
  `awdl` with rests 95th percentile 75.9 → 77.3 ms. A playout that follows the rhythm of the radio is in the code but off
  (`SEAM_MOTION_PHASE=on`): no setting won on every link.
- **When a session starts.** At the third stall within 2 s (as before), now also at the second when it follows the first within a second,
  and at the first for ten seconds after a session. A delivery gap counts towards starting one only when at least four packets arrive
  together after it; 0.8.5 took a pause of the hand followed by two packets that a retry had pushed together for a stall and then ran up
  to 60 ms late on links without stalls.
- **Hand-off echo.** When the cursor goes home to the computer that drives it, what the driver sent before it heard of the hand-off used
  to come back a round trip later. If the hand had turned by then, the driver crossed again from an incomplete position and travel was
  lost, sometimes with the cursor on the wrong computer. Reproduced with every position checked: fast there and back over a 16 ms link
  18 of 36 plays wrong, 20 ms 9 of 36, 24 ms 1 of 36, 30 ms and more 0 (which is why the bench, at 30 ms, saw it only once under load).
  Now the old focus host tells the driver how much of its stream it applied and the driver applies the rest itself at once: 0 of 36 at
  16, 20 and 24 ms, 0 in 11 further sets (8 to 70 ms, `bursts`, three computers, Combine devices off). This also removes the second round
  trip for travel made while the hand-off message is on its way. The echo and its capability beacon are ordinary `Motion` messages that
  older versions ignore; an echo is sent only to a computer that sent the beacon. `SEAM_HANDOFF_ECHO=off` disables it.
- **Three computers, Combine devices off.** The old focus host dropped the driver's travel while the cursor moved on to a third computer:
  18 of 18 plays ended up to 260 units short. It is carried now: 0 of 18.
- **Weak-link bench** (`engine/weak_link_bench.rs`, in the normal test run, two seconds): a scripted hand (1000 Hz mouse, 125 Hz mouse,
  trackpad; aimed strokes, clicks, a drag, typing), a model of the sender's pacing and of eleven links, and the real replay, in virtual
  time. 0.8.5's rules against today's, 8 seeds. `awdl` is the measured link (one 13 s session in a 20 s run; `awdl-long` adds 3 s of
  absences of 200 to 420 ms); `bursts` is the shape guessed earlier from one-second samples. Pointer delay in ms, frames of 60 Hz:

  | Link | Device | Median | p95 | Frozen frames | Jump frames | Longest freeze |
  |---|---|---|---|---|---|---|
  | awdl | 1000 Hz | 39.1 → 62.0 | 78.4 → 78.7 | 351 → 118 | 11 → 7 | 100 → 83 ms |
  | awdl | 125 Hz | 2.0 → 62.0 | 76.9 → 77.0 | 368 → 147 | 13 → 7 | 100 → 83 ms |
  | awdl | trackpad | 20.0 → 62.0 | 76.6 → 76.5 | 361 → 137 | 13 → 13 | 100 → 83 ms |
  | awdl-long | 1000 Hz | 47.4 → 62.2 | 191.5 → 191.5 | 640 → 428 | 51 → 48 | 417 → 350 ms |
  | awdl-long | 125 Hz | 2.0 → 62.0 | 219.9 → 219.9 | 633 → 433 | 49 → 46 | 417 → 367 ms |
  | awdl-long | trackpad | 46.5 → 62.0 | 218.8 → 218.8 | 650 → 452 | 56 → 54 | 417 → 350 ms |
  | bursts | 1000 Hz | 63.0 → 63.0 | 87.9 → 87.6 | 287 → 206 | 21 → 27 | 183 → 183 ms |
  | bursts | 125 Hz | 62.0 → 62.0 | 93.0 → 93.1 | 323 → 225 | 34 → 24 | 183 → 183 ms |
  | bursts | trackpad | 62.0 → 62.0 | 91.0 → 91.0 | 326 → 217 | 39 → 26 | 183 → 183 ms |
  | single bad seconds | 1000 Hz | 3.0 → 3.0 | 75.2 → 75.6 | 116 → 92 | 9 → 8 | 250 → 250 ms |
  | single bad seconds | trackpad | 2.0 → 2.0 | 75.2 → 75.2 | 126 → 103 | 14 → 11 | 250 → 250 ms |
  | 3% loss | 1000 Hz | 4.0 → 4.0 | 15.9 → 13.9 | 8 → 1 | 0 → 0 | 50 → 17 ms |
  | 8% loss | 1000 Hz | 8.2 → 7.2 | 64.0 → 16.3 | 21 → 10 | 1 → 0 | 50 → 17 ms |
  | jitter 0 to 30 ms | 1000 Hz | 26.9 → 26.7 | 32.7 → 31.8 (p99 84.1 → 33.1) | 41 → 34 | 0 → 0 | 50 → 33 ms |
  | jitter 0 to 30 ms | trackpad | 21.5 → 20.4 | 72.2 → 30.5 | 166 → 160 | 7 → 5 | 50 → 17 ms |

  The frames counted are those in which the hand moved or the pointer owed motion: about 3,700 per row on `awdl`, 1,900 on `bursts`,
  1,700 elsewhere. The median on `awdl` moves because the delay inside a session is now the same for all motion; the tail (p95, p99,
  worst) does not grow on any link. An ideal playout of the same 60 ms that knew exactly when the session is on would leave 63 to 73
  frozen frames on `awdl`; a limit of 80 ms would leave 74 to 101 with today's rules (not changed: the owner chose 60). Clean, slow
  (40 ms), 1% loss, two stalls 1.4 s apart, and 125 Hz and trackpad under loss: the same to within one frame and 0.1 ms, except two
  stalls at 125 Hz, p95 34.9 → 28.1 ms. Keys and buttons: in order and complete on every link, delays identical before and after (they
  never wait in the replay): median 2 ms; worst 97 ms on `awdl`, 409 ms on `awdl-long`, 224 ms on `bursts` (the hold itself); 202 to
  217 ms when a stream segment is lost (the retransmission); 32 ms under jitter.
- **Relay bench** (real engines, real time, old and new rules from one binary in interleaved pairs, medians; frozen frames of about
  200 per scenario). Its `awdl` session lasts only 2.1 s of each 3 s scenario, two of its nine absences are spent on recognising it,
  and two of the three motion scenarios never pause, so it shows the direction, not the size: `awdl` (4 pairs) 1000 Hz 17.1 → 13.5
  (ranges 16.8 to 17.8 and 13.2 to 14.0), jump frames 6.8 → 4.5, median delay 45 → 64 ms, p99 92 → 93 ms; 125 Hz 15.6 → 13.8 and stop
  and start 11.6 → 10.2 (ranges overlap). `bursts` (3 pairs): 1000 Hz 36.0 → 33.0, the other two within their ranges. `w2` (4 pairs):
  1000 Hz and 125 Hz unchanged (frozen 11.2 / 11.4 and 15.9 / 14.9, median delay 2.5 / 2.4 and 0.4 / 0.5 ms); stop and start median
  delay 16.2 → 2.5 ms, frozen 13.9 → 11.8 (0.8.5 mistook the hand's stops for stalls there). `clean`, `w1`, `scan`, `w3` (2 pairs):
  no difference beyond run-to-run noise. Keys and buttons: the same in every profile (`awdl`: median 3.9 ms, p99 83 ms, both).
- **Early motion in order.** Motion that reaches a computer before the grant that starts its epoch used to be kept as its newest
  sample only. That is the right total but not the path: a hand that went in and back out before the grant arrived became one move
  straight out of the entry edge, which the entry guard refuses, and the travel was lost (425 units in every run of the crossing bench
  on a link where motion runs up to 250 ms ahead of the control stream). The samples are now kept in order, up to 256 per peer, and
  applied one by one after the grant. On one path motion is rarely more than a sample or two ahead of a grant (a grant that waits for
  a retransmission is the exception); the case that showed it is the prototype below.
- **Prototype, off by default: input over several network paths** (`SEAM_MULTIPATH=1` on both computers; without it nothing new is
  sent and the relay bench cannot tell the build from the one before: `awdl`, clean and `bursts`, interleaved, every median within the
  run-to-run range). With it, motion datagrams and copies of keys, buttons and scroll go to every address the two computers share that
  answers; the first copy counts, once and in order. Relay bench with a simulated second path, `awdl`, 5 rounds: 1000 Hz pointer p99
  93 ms and 13.5 frozen frames of 208 on one path, 2.9 ms and none with a cable beside it, 10.4 ms and none with mild Wi-Fi, no gain
  in delay with a second address on the same radio; keys p99 83 → 0.8 ms with the cable. With the rare long absences (`awdl-long`):
  395 → 3.0 ms, 46 frozen frames → 0. The session playout then stays out of the way (virtual bench: no packet held with a cable).
  The hand-off echo works with it (crossing bench with real engines and a loopback second path, every position checked). **Never
  run on two computers:** whether the systems send each copy out of the intended interface is unknown, and no UI shows it. A
  security review found nothing above low severity and tightened it (the source-address check is relaxed only for a peer that
  announced multipath and never for audio; only local-network addresses are offered or probed); it lists what must be decided
  before the switch may default to on.
- **One measured-link profile.** `awdl` and `awdl-long` mean the same in the relay bench and the weak-link bench
  (`link_profile::awdl_ready`).
- **The cause of the stutter, named in the app (simulated; the macOS part is type-checked only, nothing ran on a Mac).** While a
  Mac's peer-to-peer Wi-Fi runs (AWDL: Handoff, AirPlay Receiver), its radio keeps leaving the network. Seam now recognises such a
  session and says so in the connection popover of the affected computer (hover or focus it in the list): one sentence, then
  "What helps": connect the Mac with a network cable; set the router's 5 GHz channel to 44 or 149; turn off Handoff; turn off
  AirPlay Receiver (System Settings, General, AirDrop & Handoff). The note stays for five minutes after a session, never appears
  as a banner or notification, and "Don't show again" removes it for good (Settings, General, "Connection tips" brings it back).
  The channel advice is common practice, not documented by Apple, and none of the four has been tried on the measured Mac yet.
  - On any computer the session is recognised from the timing of the heartbeats and keepalives that are sent anyway: late ones
    and punctual ones fall on opposite sides of a cycle of about 262 ms. The hint is shown when the other computer is a Mac. On
    the measured shape, 27 sessions: 27 found within 6 s while the Mac is idle or being driven; 19 found, after 16 s in the
    middle, while the Mac sends audio or motion (the 8 missed are short).
  - On the Mac itself the sent-packet counter of the `awdl0` interface is read once a second while a computer is connected, and
    counts only together with seconds in which the Mac's connections were held up: 27 of 27 within 4 s in simulation. No new
    permission, no prompt, nothing sent. Whether the real counter behaves as simulated is not verified.
  - Not a session, in simulation: a calm link with the counter rising, loss of 1 to 8%, a slow link, jitter, pauses at random
    times or on another grid, a single bad second (0 false seconds in about 180,000). Known limit: on a Mac a stutter of another
    cause that starts beside a chance counter rise can be named as a session (11 of 240 such episodes).
  - Each computer decides by itself: no wire change, no extra traffic. A peer that is not a Mac never gets this note; the plain
    "connection is unsteady" line of 0.8.3 stays as it was.
- `link-quality.tsv` has four new columns: `awdl_tx_pkts` (packets the Mac sent on `awdl0`), `awdl_rhythm` (0 to 200, about 120
  in a session), `awdl_period_us` and `awdl_session` (0 no, 1 by the link's rhythm, 2 by the Mac's counter). The file of the older
  version is kept once as `link-quality.previous.tsv`.

Staying connected when the network misbehaves (branch `t3/connection-stability-hardening`). Protocol 8, no new wire message, every
rule one-sided. **All of it is simulated:** real engines with the product's timing on loopback, mock devices, a relay that misbehaves
on a script, a scripted user who moves, types, holds Shift and clicks (41 faults).
A stalled TCP stream is a model (retransmissions 0.3, 0.9, 2.1, 4.5, 9.3 s after the first send), not a measurement. Nothing has
run on two computers.

- **Three computers, one broken link.** The user at computer B works on computer C; A and B lose each other. A used to repair the
  focus of B and C over its whole link to C, C then refused B's input as old, and B was told nothing: pointer and keys stopped for
  as long as the other link was down (2.3 s and 18 keys in the matrix, only because the fault ended there). Now a computer that
  neither drives nor holds the cursor leaves the focus to the two that share it: freeze 8 to 18 ms, no key lost. A 0.8.5 computer
  in the bystander's place behaves as before. `SEAM_BYSTANDER_REPAIRS_FOCUS=1` restores the old rule.
- **A control stream that stands still ends the link.** Keys, buttons and focus travel on the TCP stream; datagrams alone used to
  keep the link "connected", so the pointer moved and nothing typed arrived, and when the stream opened everything was replayed
  (22 keys and clicks 9 s late, after the emergency hotkey). Now 6 s without a message on the stream (pings are 250 ms apart)
  ends the link like a timeout: keys released, cursor home, a new connection dialled at once (up 0.1 to 0.3 s after the path
  opens; in the model the old stream moved again only 18.9 s after it stopped). What was in the old stream is dropped.
  `SEAM_CONTROL_TIMEOUT_MS=0` restores the old rule; a number sets another limit.
- **A letter that is down when the network stops** stayed down on the other computer, repeating, until the link was declared dead
  (4.0 s) or the stream moved (2.1 s after 1 s of silence, 4.5 s after 3 s). After 1 s of silence on the stream the receiving
  computer now lets go of that peer's keys that repeat (all but modifiers): at most 1.4 s longer than under the hand. Mouse
  buttons and modifiers are not touched, so a drag survives what it survived before. Cost: a key really held through more than
  1 s of silence stops and must be pressed again. `SEAM_HELD_KEY_GUARD_MS=0` restores the old rule; a number sets another time.
- **A computer that changed its address** was reached 1.2 to 2.7 s after its new address was known, because each dead old address
  was waited out first. A peer's addresses are now tried 150 ms apart in the same order of preference, and a new address joins a
  round already in flight (at most once in 2 s): 175 to 190 ms. `SEAM_DIAL_STAGGER_MS=0` restores one address at a time.
- **One connection per drop.** A peer known from a typed address and from discovery was dialled by two tasks; every drop was
  followed by two or three connections, each of which released keys and synced the focus again. The manual dialler now leaves
  the peer to discovery's dialler while that one has the address. `SEAM_DIAL_TWICE=1` restores the old rule.
- **UDP that does not get through is named.** While a link runs on its TCP fallback, the connection popover says that the fast
  packets are not arriving and that a firewall or a VPN usually blocks them (syntax-checked; not seen in the running app). No
  stuck state was found in the fallback logic: it returns to UDP 0.1 s after the path opens.
- **Unchanged, and measured:** silence up to 3 s is ridden out with no key lost; after it keys come back later than the pointer
  (2.1 s after 1 s, 4.4 s after 3 s in the model), because the stream waits for its next retransmission. A link silent for more
  than 4 s is dropped at 4.0 s: every key and button released, cursor home, keys typed into it lost, reconnect 0.3 to 0.4 s after
  the network returns (after 30 s of silence: 1.4 s with no announcement from the peer, 0.03 s with one). AWDL sessions: nothing dropped, keys at most as
  late as the longest absence. 40 reconnects in a row: handles 278 to 278, memory +0.2 MiB.

## 0.8.5 (2026-12-11, protocol 8)
- Fixed: a security weakness in how a space is found by its join code. Update every computer, then create a new join code.
- Better: "Allow new computers" turns itself off after a computer joins, or after 10 minutes.
- Better: removing a computer creates a new join code, so it cannot come back with the old one.
- New: Settings shows the join code with a "New code" button, and suggests a password when the space has none.
- Better: Seam now lives at github.com/seam-app/Seam. Updates keep arriving on every installed version.

Update every computer: one on 0.8.4 or older cannot find a 0.8.5 space by its code. Computers already in a space keep working together while they update one at a time.

### Details
A security release, from a review of 0.8.4. Protocol 8, no protocol change: computers that are already in a space keep working across 0.8.0 to 0.8.5. Nothing below has run on real hardware yet.

What to do after updating:
1. Update Seam on every computer.
2. On the computer that created the space, press "Create new code" in the notice Seam shows (or Settings, Join code, "New code"). Computers that are already in the space stay connected; the password stays the same.
3. On a network you share with other people (an office, a dorm, a café), set a password for the space.

Why a new code: 0.8.4 and older announced the join code on the local network in a form that did not protect it well enough. Someone on the same network could, with enough computing, work the code out; a space without a password was then open to them while "Allow new computers" was on. 0.8.5 announces the code in a form that cannot be worked out in practice, and never announces the old form. A code that an older version already announced on a shared network should be replaced.

Finding a space across versions:
- A computer on 0.8.5 finds spaces created on any 0.8 version by their code.
- A computer on 0.8.4 or older does not find a space whose creator runs 0.8.5: it says "No space found with this code". Update it, or use "Connect by IP" with the address of the computer that created the space, which still works.

Joining:
- "Allow new computers" turns itself off as soon as a computer joins, and after 10 minutes if nothing joined. Seam says so when it happens, and Settings shows why it is off. To add another computer, turn it on again.
- Removing a computer creates a new join code at once (same password) and says so. The removed computer's code no longer works, also after "Allow new computers" is turned on again. To let it back in, give it the new code.
- If the space has a password that was set in 0.8.2 or older, this computer does not have it stored and cannot create a new code by itself. After a removal it then asks for a new code before joining can be turned on: set the password again (Settings, Password, Change), then press "New code".
- A computer that is not the creator stops showing the join code once the creator may have changed it, and says on which computer to look.
- The limit on failed join attempts counts an attempt when it starts, not when it ends. Before, several attempts made at the same moment all got through each time the limit ran out. A join that breaks off half way now counts as an attempt; five within a minute from one computer cause a short pause (2 seconds, growing to 60), and a successful join clears it.
- The create dialog recommends a password on shared networks. Settings shows "No password" with the same advice. A password stays optional.

Other:
- A computer no longer announces its name to the whole local network. Other computers learn it after they have proved they belong to the space.
- The one-line installers check the download against the checksum GitHub records for the release file and stop if it does not match.
- Updated libraries that had published security advisories (snow, serde_json).

New address:
- The repository moved to the `seam-app` organisation. Links, the install scripts, the site and the Homebrew command (`brew install --cask seam-app/seam/seam`) use the new address; old links are redirected by GitHub.
- From this version on, Seam reads new update files (`latest-v2.json`, and `beta-v2.json` on the Beta channel) and accepts update downloads only from the new address.
- Every release still carries `latest.json` and `beta.json` for 0.8.4 and older, with download links under the repository's former address: those versions accept no other. They update as before.
- Both sets announce the same version with the same signatures. The signature check is unchanged on both channels.


## 0.8.4 (2026-12-11, protocol 8)
- Fixed: a fast movement from a Mac's screen to another computer no longer throws the cursor back onto the Mac.
- New: Settings has a Version section with the version, the update channel and "Check for updates".
- New: a Beta update channel, chosen per computer, gets test versions before they are released. Stable is the default.
- Better: on an unsteady connection the cursor on the other computer lags less (at most 60 ms instead of 80 ms).
- Better: on a Mac, the hidden cursor now rests in the middle of the display it left.

Works with 0.8.0 to 0.8.3; computers can update one at a time. The crossing fix needs it on the Mac whose mouse or trackpad you use.

### Details
Works together with 0.8.0 to 0.8.3, no protocol change. The crossing fix needs the new version on the Mac whose mouse or trackpad you use. The cursor changes below have not run on real hardware yet.
- Fixed (0.8.3): a fast movement from a Mac's screen to another computer threw the cursor back onto the Mac, near the middle of its screen, so only a slow movement could cross. Any speed crosses now, and the movement made during the crossing is kept.
- Mac: the hidden cursor now rests in the middle of the display it left, not of the largest display.
- Cursor on an unsteady connection: during an episode of repeated stalls the pointer on the controlled computer is now up to 60 ms late instead of up to 80 ms. The price is a slightly less even movement in such an episode (in the measured case 35 still frames out of 212 instead of 27; 87 without this feature).
- Correction to 0.8.3: the step that was meant to turn off the pause macOS can apply after the hidden cursor is moved had no effect, as a measurement on a real Mac showed. It is removed.
- For testing: `SEAM_MOTION_STEADY` also takes a number from 20 to 80, the delay limit in milliseconds.
- Settings has a new **Version** section: the version this computer runs, the update channel, and "Check for updates" (moved here from General).
- New update channel choice, per computer: **Stable** (the default) gets released versions only. **Beta** also gets test versions before they are released. Choosing Beta asks first: beta versions are for testing, some things may work worse or break, and all computers in a Space should run the same version.
- A beta version is marked with a "Beta" tag next to its version number. Its number looks like `0.8.5-beta.1`.
- Going back to Stable installs nothing and removes nothing: a computer that already runs a beta keeps it until a newer stable version is released. Seam never goes back to an older version.
- Beta versions are signed with the same key and checked the same way as released versions.

## 0.8.3 (2026-12-10, protocol 8)
- Better: crossing to another computer keeps the whole movement of your hand, also during the hand-off.
- Better: on an unsteady connection the cursor moves evenly instead of freezing, and sound breaks up less.
- Better: joining says clearly why it failed: space closed, computer removed, wrong password, space full, port busy.
- New: the owner of a space can see and copy its password in Settings.
- Fixed: on Windows, the drawn pointer of a computer without a mouse no longer flashes or goes missing.

Works with 0.8.0 to 0.8.2; computers can update one at a time. Update the computer that created the space first.

### Details
Works together with 0.8.0 to 0.8.2, no protocol change: computers can update one at a time. Update the computer that created the space first (the new join messages depend on it); the edge fixes need the new version on the computer whose mouse or trackpad you use. Nothing below has run on real hardware yet.
- Crossing to another computer no longer loses the part of the movement that went past the screen edge: the cursor appears on the other screen as far in as the hand moved. Before, every crossing made with a computer's own mouse or trackpad dropped up to one whole step of the movement.
- With "Combine devices" off, crossing back to the computer whose mouse or trackpad you use no longer loses the movement made during the hand-off (0.8.2 fixed this only with "Combine devices" on).
- Movement sent in the first instant after a crossing is no longer held back until the next movement when it arrives before the hand-off message.
- Mac: Seam now turns off the pause macOS can apply to the trackpad and mouse after the hidden cursor is moved to its resting place, which happens at every crossing away from the Mac. Not yet confirmed on a real Mac. (Later measured: this had no effect. Removed in 0.8.4.)
- Windows, computer without a mouse: when a computer joins or reconnects, the drawn pointer no longer flashes for a moment on the computer that does not hold the cursor.
- Windows: the drawn pointer comes back by itself if its window is closed, hidden or moved by something else, and after a failed attempt to create it. It is redrawn after a display, scaling or theme change, after sleep, and every two seconds while it rests.
- New diagnostic file `pointer-overlay.tsv` (next to `link-quality.tsv`): one line each time the drawn pointer is armed, disarmed, shown, hidden, raised or recreated, with the reason. Fixed words and numbers only. If the pointer vanishes, note the time and send this file.
- Still not possible: the drawn pointer cannot appear above the Start menu, the notification panel, Alt+Tab, a full-screen game that takes over the screen, or the administrator prompt and lock screen. See the Windows setting described in the notes for a computer that never has a mouse.
- Joining a space that is closed to new computers now says so, at once, instead of "no space found" after four seconds.
- A computer that was removed from a space is told that when it tries to join again, and what to do.
- Removing a computer closes the space to new ones. The owner now gets a message about it.
- A wrong password is reported in about half a second instead of a second and a half.
- A full space, and a network port that another program is using, have their own messages.
- Settings: the owner can see the current space password (eye button) and copy it. It is hidden by default and hides itself again after 30 seconds. Seam keeps it in the protected store of the operating system (Windows account, macOS Keychain), only on the computer that created the space. A password that was set in an older version shows up after it is set once more.
- Cursor on an unsteady connection: when the connection keeps stalling for a moment again and again (a Wi-Fi radio that leaves its channel many times in a row), the pointer on the controlled computer now moves evenly instead of freezing and sweeping in turns. During such an episode it is up to 80 ms late; a click or a key still lands exactly where the hand is. It returns to normal about a third of a second after the stalls stop. A steady connection and single stalls behave as in 0.8.2.
- The connection popover of a computer says, in one calm line, when that computer's connection is unsteady, and whose side it is when Seam can tell (the other computer's, or this one's).
- Audio: when stalls come in rounds with pauses of 2 to 3 seconds, the stall reserve is now kept through the pause instead of being dropped and rebuilt at the start of every round, so the sound breaks up less at the start of each round.
- macOS: Seam tells the system which of its connections carry input and which carry audio, so that input sent from a Mac goes first on Wi-Fi. Seam's own network discovery no longer uses the AirDrop interfaces.
- For testing: `SEAM_MOTION_STEADY=off` turns the even playout off, `SEAM_SERVICE_TYPE=off` turns the macOS marking off.

## 0.8.2 (2026-12-10, protocol 8)
Works together with 0.8.1 and 0.8.0: computers can update one at a time.
- Crossing back to the computer whose trackpad or mouse you are using no longer loses part of the movement, so the cursor needs less extra push at the edge.
- Windows: the pointer Seam draws on a computer without a mouse stays visible over taskbar previews, menus and tooltips.
- After a short network stall the pointer on the controlled computer no longer makes one long jump. It sweeps quickly along the path it missed, for at most 80 ms. Nothing changes while the connection is steady.
- `link-quality.tsv` has three new columns: audio bytes received, and how much motion was replayed after stalls. The file of the older version is kept once as `link-quality.previous.tsv`.
- Audio on a Mac that plays the sound: Seam now asks macOS for audio blocks of the size it works in (10 ms). In simulation this lowers the delay by 4 to 22 ms and gives fewer short dropouts; not yet heard on a real Mac.
- `audio-delay.tsv` has two more columns: the audio block size the device asks for and the size of the stall reserve.
- Joining: a failed join now says why. Wrong password, no space with this code, joining turned off, too many wrong attempts, an older or newer Seam, or a computer that was found but cannot be reached (usually a firewall) each have their own message.
- Joining: a wrong password is reported in one to two seconds instead of after a long wait. Addresses that do not answer no longer hold the join up.
- Joining can be cancelled: while it runs, Back turns into Cancel (Esc works too).
- "Connect by IP" inside a Space tells a dead address from a computer that is not in this Space.
- No protocol change. A computer with this version gets the new messages even when the Space owner still runs 0.8.1.

## 0.8.1 (2026-12-09, protocol 8)
Works together with 0.8.0: computers can update one at a time.
- Audio: when the connection stalls again and again, playback keeps a larger reserve so the sound breaks up less. The reserve is released as soon as the connection is steady, and nothing changes on a healthy network.
- Windows: the pointer is now visible on a computer that has no mouse of its own while another computer controls it.
- Link diagnostics in `link-quality.tsv`: numbers only, to find out whether a stall came from the network or from one of the computers.
- Clipboard: what you copy on a computer after Seam was restarted there arrives on the others again. Before, it was ignored until another computer copied something.
- A removed computer can join the Space again once the owner turns "Allow new computers" back on. While it is off, removed computers stay blocked.
- No more repeated "connect failed" messages while another computer is off or asleep.
- "Leave space" asks for a second click, with a clearer warning for the owner.
- Copying files that are larger than "Max file size", too many, or unreadable now shows a message instead of doing nothing.
- If Seam cannot start its network, the window says so. A Space that could not be created or joined is no longer kept.
- A damaged settings file now gives an error message with the file's location instead of Seam closing silently. Seam does not change the file.
- "Connect by IP" shows why it failed. Ctrl+Z and Ctrl+S no longer act on the layout while you type in a text field. An empty file is shown as 0 KB.

## 0.8.0 (2026-12-08, protocol 8)
Every computer in the Space must update to 0.8.0: it does not connect to older versions.

- **Updates inside the app.** Seam checks for a new version, shows it in the title bar, Settings and the tray, and installs it with one click. Updates are signed.
- Seam is now open source under the MIT license.
- Combine devices: a click with the mouse of one computer now brings the keyboards of the others to that computer.
- Fewer cursor jumps to the centre of the screen when crossing from a Mac to Windows.
- After the emergency hotkey, other computers cannot take the cursor back until you cross an edge or click.
- The Space password can no longer be guessed offline by a device that pretends to be the owner.
- Security hardening from a full review: stricter limits on joining, on clipboard and file transfers, and on what a removed member can still do.
- Locking the monitor arrangement is now a setting of each computer.

## 0.7.0 (2026-12-03, protocol 7)
- After sleep, unlock or a restart, each computer's own mouse, trackpad and keyboard control that computer until you cross an edge.
- The cursor enters at the edge it crossed, instead of sometimes jumping to the centre.
- Audio delay no longer grows during long playback. Simulated worst-case p99 fell from 429 to 144 ms (Windows to Mac) and from 241 to 160 ms (Mac to Windows).
- Large files start transferring sooner: first data after 16 ms instead of 140 on a clean link.
- Audio delay diagnostics in `audio-delay.tsv`.

## 0.6.0 (2026-12-02, protocol 7)
- The cursor returns home when the other computer sleeps, turns its display off or stops accepting input.

## 0.5.0 (2026-11-30, protocol 6)
- Copying files is instant. The transfer starts when you paste.
- Much faster recovery after a network drop, steadier audio on weak Wi-Fi, lower idle CPU.

## 0.4.0 (2026-11-29, protocol 5)
- Lower cursor, keyboard and audio latency.
- File transfers can be cancelled and are faster, without slowing the cursor.
- Monitor layouts are remembered for each set of connected displays.
- Centre snapping in Arrange.

## 0.3.0 (2026-11-28, protocol 4)
- Any mix of mice, trackpads and keyboards works on whichever computer has the cursor.
- System audio can play on any computer in the Space.
- Displays of one computer can be arranged separately.
- Connection quality display and about 79% less motion traffic.

## 0.2.2 (2026-11-28, protocol 3)
- Fixed the cursor jumping back by itself, repeated file transfers and a misplaced Join button.

## 0.2.0 (2026-11-28, protocol 3)
- One cursor for the whole Space, device combining, real mouse and trackpad scrolling on the Mac.
- Clipboard and file sync.
- Join password, closing a Space to new members, removing members, security audit.
- Runs in the background. Windows installer.

## 0.1.0 (2026-11-27, protocol 2)
- First version: shared mouse and keyboard between Windows and macOS, with a visual monitor arrangement.
