# Changelog

All computers in a Space should run the same version. A different protocol number means they must.

How each version is written (from 0.8.3 on). The part above `### Details` is what the GitHub release and the update
notice in the app show, so it must be readable in fifteen seconds:

- At most five bullets, one line each, in plain words, each starting with `Fixed:`, `New:` or `Better:`.
- Then one line on compatibility: which versions it works with, and whether every computer must update.
- No Markdown beyond the bullets (no bold, code or links): the app shows this text as it is.
- Everything else, with every number and caveat, goes under `### Details` in the same section.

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
