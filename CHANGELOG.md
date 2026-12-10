# Changelog

All computers in a Space should run the same version. A different protocol number means they must.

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
