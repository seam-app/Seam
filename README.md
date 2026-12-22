<div align="center">

<img src="app/src-tauri/icons/128x128.png" width="96" alt="Seam logo">

# Seam

**Use one mouse and keyboard for two computers: your Windows PC and your Mac.**

Push the mouse past the edge of one screen and it is on the other computer, and the keyboard follows.
Copy on one and paste on the other, and play the sound of one through the speakers of the other.
Free and open source. Linux is experimental.

[![Latest release](https://img.shields.io/github/v/release/seam-app/Seam?label=release)](https://github.com/seam-app/Seam/releases/latest)
[![CI](https://github.com/seam-app/Seam/actions/workflows/ci.yml/badge.svg)](https://github.com/seam-app/Seam/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS%20%7C%20Linux%20%28experimental%29-lightgrey)

[Website](https://seam-beta.vercel.app) · [Install](#install) · [Quick start](#quick-start) · [Questions](#questions) · [Build from source](#build-from-source) · [Contributing](CONTRIBUTING.md)

<img src="assets/demo.gif" width="640" alt="Animation: the cursor and keyboard move from a Windows PC to a MacBook, an image copied on one is pasted on the other, and the PC's music plays through the speakers by the MacBook">

If Seam is useful to you, a star helps other people find it.

</div>

## Why Seam

- **Set up with a code.** No server and client to configure: create a space on one computer and type its code on the
  others. They find each other on your network.
- **Any computer can drive any other** (except Linux in a Wayland session). Arrange every monitor of every computer the
  way they stand on your desk.
- **One clipboard.** Text, pictures and files: copy on one, paste on another.
- **Sound too.** Play one computer through the speakers or headset of another.
- **Yours alone.** No account, no cloud, no telemetry. Encrypted end to end, on your own network. Free under the MIT
  license. The Windows installer is under 6 MB.
- **Never stuck.** `Ctrl+Alt+Shift+Esc` (`⌃⌥⇧Esc` on a Mac) brings the mouse and keyboard back at any time.

## Install

**Windows 11** (Windows 10 is best effort). Open **PowerShell**, paste this line and press Enter:

```powershell
irm https://raw.githubusercontent.com/seam-app/Seam/main/scripts/install-windows.ps1 | iex
```

Or download `Seam_<version>_x64-setup.exe` from the **[latest release](https://github.com/seam-app/Seam/releases/latest)**
and see [Manual install](#manual-install) for the warnings Windows shows.

**macOS 15 or newer**, Apple Silicon or Intel. With [Homebrew](https://brew.sh), in **Terminal**:

```sh
brew install --cask seam-app/seam/seam
```

<details>
<summary>macOS without Homebrew</summary>

```sh
curl -fsSL https://raw.githubusercontent.com/seam-app/Seam/main/scripts/install-macos.sh | bash
```
</details>

Or download `Seam_<version>_universal.dmg` from the **[latest release](https://github.com/seam-app/Seam/releases/latest)**.
The first launch needs a few extra clicks, see [Manual install](#manual-install).

**Linux**, 64-bit Intel or AMD: **experimental, tested by machine only and not yet on a real Linux desktop**. Read
[Linux is experimental](#linux-is-experimental) first; it also says how to install while 0.8.6 is still a beta.

```sh
curl -fsSL https://raw.githubusercontent.com/seam-app/Seam/main/scripts/install-linux.sh | bash
```

The one-line commands install the latest release, with no security warnings on the way; on Windows and macOS they also
start Seam. Running them again later updates Seam. After the first install Seam updates itself, except a `.deb` or
`.rpm` on Linux, where it tells you that a new version is out. All computers in a Space should run the same version.

## Quick start

Computers that work together form a **Space**.

1. On the first computer press **Create space**. Seam shows a join code. You can add a password.
2. On every other computer press **Join** and type the code.
3. Open **Arrange**, drag the monitors so that their edges touch the way they stand on your desk, and press **Apply**.
4. Move the cursor across a shared edge. You now control the other computer.

<img src="assets/screenshot.png" width="820" alt="Seam with three computers arranged on one canvas">

Closing the window keeps Seam running in the tray. Choose **Quit** in the tray menu to stop it.

> **Emergency release:** press **`Ctrl+Alt+Shift+Esc`** (`⌃⌥⇧Esc` on a Mac) at any time to return the cursor and
> keyboard to the computer in front of you. Seam also does this by itself when the other computer stops answering,
> goes to sleep or disconnects.

## After installing

**Windows.** When Windows Firewall asks, allow Seam on **private** networks.

**macOS.** Seam asks for the permissions it needs, in **System Settings → Privacy & Security**:

- **Accessibility**: to move the cursor and type on this Mac.
- **Input Monitoring**: to read this Mac's mouse and keyboard.
- **System Audio Recording**: only if you send this Mac's sound to another computer.

Quit and reopen Seam after granting them.

<details>
<summary><b>macOS: permissions are switched on, but Seam says they are missing</b></summary>

This happens when an older copy of Seam was installed before. Reset the permissions and grant them again:

```sh
curl -fsSL https://raw.githubusercontent.com/seam-app/Seam/main/scripts/install-macos.sh | SEAM_RESET_PERMISSIONS=1 bash
```
</details>

**Linux.** See [the step for Wayland and the firewall ports](#linux-is-experimental).

## Linux is experimental

**So far Seam for Linux has been tested by machine only: automated tests on a server with no desktop. Nobody has used
it on a real Linux desktop yet.** Expect faults. If you try it, please
[report](https://github.com/seam-app/Seam/issues/new/choose) what works and what does not.

What it can do depends on your session. `echo $XDG_SESSION_TYPE` in a terminal prints which one you have.

| Session | Controls other computers | Can be controlled | Clipboard |
| --- | --- | --- | --- |
| **X11** (for example Linux Mint, Xfce) | Yes | Yes | Yes |
| **Wayland with GNOME** (the default on current Ubuntu and Fedora) | Not yet | Yes, after the step below | Not checked |
| **Wayland with KDE Plasma, Sway, Hyprland and others** | Not yet | Yes, after the step below | No |

"Yes" means that automated tests passed, not that a person has seen it work. On Wayland those tests end at the
system's input devices: where a real desktop then puts the pointer is not known.

Seam needs a 64-bit Intel or AMD processor, and PipeWire or PulseAudio for sound (only PulseAudio has been tested). The
AppImage is built to update itself, which has not been tried yet. A `.deb` or `.rpm` install tells you when a new
version is out.

**Packages.** Besides the one-line command in [Install](#install), there is an `.AppImage`, a `.deb` and an `.rpm` on
the **[Releases page](https://github.com/seam-app/Seam/releases)**. Linux packages start with version 0.8.6. If the
command finds none, 0.8.6 is still a beta: see "Installing a beta" below.

**One step on Wayland.** Other computers can control this one only after you allow Seam to create a virtual mouse and
keyboard. This lets **every** program you run type and click as you, not only Seam. The install script asks: answer `y`.
If you installed a `.deb` or `.rpm` yourself, run:

```sh
sudo sh /usr/share/seam/wayland-control.sh enable
```

**Firewall.** If yours is on, allow TCP `24800` and `24801`, and UDP `24800` and `5353`.

<details>
<summary><b>Linux: installing a beta, firewall commands, more about Wayland, smaller differences</b></summary>

**Installing a beta.** The install script takes the latest stable release. To install a beta, name one from the
[Releases page](https://github.com/seam-app/Seam/releases), for example:

```sh
curl -fsSL https://raw.githubusercontent.com/seam-app/Seam/main/scripts/install-linux.sh | SEAM_VERSION=0.8.6-beta.3 bash
```

**Firewall** with `ufw` (Ubuntu, Linux Mint):

```sh
sudo ufw allow 24800:24801/tcp && sudo ufw allow 24800/udp && sudo ufw allow 5353/udp
```

With `firewalld` (Fedora, openSUSE):

```sh
sudo firewall-cmd --permanent --add-port=24800-24801/tcp --add-port=24800/udp --add-port=5353/udp
sudo firewall-cmd --reload
```

**Wayland.** If the other computers still cannot control this one after the step above, log out and in again. If you
said no to the install script, run it again. To take the permission back, run the command above with `disable` instead of
`enable`; removing the `.deb` or `.rpm` does it too. To control other computers from Linux, log in to an X11 (Xorg)
session, if your system offers one.

**Smaller differences from Windows and macOS**

- In a Wayland session Seam cannot read this computer's keyboard, so Seam's own shortcuts (jump keys, Stay here, the
  emergency release) do nothing when pressed on it. Its mouse and keyboard always stay with it.
- Files copied on another computer are transferred to Linux at once, not when you paste.
- While a Linux computer sends its sound to another one, its own speakers keep playing.
- In an X11 session, touchpad scrolling from another computer arrives in steps, like a mouse wheel.
- Moving monitors in **Arrange** does not change the monitor settings of the Linux desktop.
- Some desktops, such as GNOME on Fedora, show no tray icon. After closing the window, start Seam again to bring it back.
- Computers with Seam 0.8.5 or older show a Linux computer as a Windows one.
- There is no ARM build, Flatpak or Snap.
</details>

## More features

Features marked "From 0.8.6" are only in the beta for now: see [Stable and Beta](#stable-and-beta).

- **No fixed "server".** Every computer can drive every other one from its own mouse and keyboard. (The exception is
  Linux in a Wayland session.)
- **Jump keys.** `Ctrl+Alt+Shift+1`, `2` or `3` takes the cursor and keyboard straight to that computer,
  counted from the left. You can change the keys. From 0.8.6.
- **Stay here.** Pin the cursor to one computer, so that a screen edge does not take it away in a game or a full-screen
  video. From 0.8.6.
- **Clipboard history.** Get back any of the last 20 texts and images a computer's clipboard held, from any of your
  computers. In memory only, and never what a password manager marks as private. Off by default: turn it on in
  **Settings → Clipboard**. From 0.8.6.
- **Combine devices.** Use the mouse of one computer with the keyboard of another.
- **Files on demand.** A file copy is instant; the transfer starts when you paste.
- **Windows and macOS together.** Modifier keys are mapped between the two layouts.
- **Shortcuts by meaning.** `Cmd+C` on a Mac keyboard copies on Windows, and `Ctrl+C` on a PC keyboard copies on a Mac.
  Off by default: choose **By meaning** in **Settings → Input** on the computer you control. From 0.8.6.
- **Private by design.** No telemetry. Computers find each other on the local network and talk over encrypted
  connections (Noise protocol, ChaCha20-Poly1305).
- **Built-in updates.** New versions arrive inside the app and install with one click (a `.deb` or `.rpm` on Linux is
  updated by hand). Updates are signed.
- **Small and native.** Written in Rust with a Tauri interface. The Windows installer is under 6 MB.

## Manual install

The installers are on the **[Releases page](https://github.com/seam-app/Seam/releases/latest)**:
`Seam_<version>_x64-setup.exe` for Windows, `Seam_<version>_universal.dmg` for macOS, and three kinds for
[Linux](#linux-is-experimental).

Seam is not signed with a paid Microsoft or Apple certificate, so the browser and the system warn about a file they
do not know. The warnings are expected. This is how to get past them.

**Windows**

<img src="assets/install-windows-manual.png" width="820" alt="Windows: choose Keep in the browser, then More info, then Run anyway">

1. The browser may say the file "isn't commonly downloaded". Open the **⋯** menu next to the download and choose
   **Keep** (and **Keep anyway** if it asks again).
2. Run the file. On "Windows protected your PC" press **More info**.
3. Press **Run anyway**.

**macOS**

<img src="assets/install-macos-manual.png" width="820" alt="macOS: press Done, then Open Anyway in Privacy and Security, then confirm">

1. Open the `.dmg`, drag **Seam** to **Applications** and open it. macOS says "Seam Not Opened". Press **Done**.
2. Open **System Settings → Privacy & Security**, scroll down and press **Open Anyway**.
3. Press **Open Anyway** again and confirm with Touch ID or your password. This is needed only once.

**Linux**

In the folder with the download, use the line for your system:

```sh
sudo apt install ./Seam_<version>_amd64.deb                # Debian, Ubuntu, Linux Mint
sudo dnf install --nogpgcheck ./Seam_<version>_x86_64.rpm  # Fedora
chmod +x Seam_<version>_amd64.AppImage && ./Seam_<version>_amd64.AppImage
```

The `.rpm` carries no package signature, so `dnf` is told not to look for one. If the AppImage does not start, add
`--appimage-extract-and-run` at the end of its line.

## Stable and Beta

Each computer has an update channel in **Settings → Version**. **Stable**, the default, gets released versions only.
**Beta** also gets test versions before they are released; they may work worse or break. Choose it on every computer in
the Space, at your own risk. Switching back to Stable keeps the installed beta until a newer stable version comes out.

## Uninstall

**Windows**, in PowerShell (or use **Settings → Apps → Installed apps**):

```powershell
& "$env:LOCALAPPDATA\Seam\uninstall.exe"
```

**macOS**:

```sh
brew uninstall --cask seam
```

If you installed without Homebrew, quit Seam and move it from **Applications** to the Trash.

**Linux**, for a `.deb` or `.rpm`:

```sh
sudo apt remove seam   # Debian, Ubuntu, Linux Mint
sudo dnf remove seam   # Fedora
```

<details>
<summary>Linux: removing the AppImage</summary>

Quit Seam, then delete the file. If the install script put it there:

```sh
rm ~/.local/bin/Seam.AppImage ~/.local/share/applications/seam.desktop
```

If you allowed the virtual mouse and keyboard for Wayland, take that back too, then restart the computer:

```sh
sudo rm /etc/udev/rules.d/60-seam-uinput.rules
```
</details>

## Network

Seam works on a local network (Wi-Fi or Ethernet). It uses:

| Port | Purpose |
| --- | --- |
| TCP and UDP `24800` | Control, input and audio (encrypted) |
| TCP `24801` | Clipboard and file transfers (encrypted) |
| UDP `5353` | mDNS discovery of other computers |

If discovery is blocked on your network, you can connect by address from the app.

## Build from source

You need the [Rust toolchain](https://rustup.rs/). No Node.js or bundler is required: the interface in `ui/` is plain
HTML, CSS and JavaScript.

- **Windows:** Visual Studio Build Tools with the *Desktop development with C++* workload, and the WebView2 runtime
  (included in Windows 11).
- **macOS:** Xcode Command Line Tools (`xcode-select --install`).
- **Linux** (experimental), on Ubuntu 22.04 or newer: `sudo apt install build-essential pkg-config patchelf file rpm
  xdg-utils libwebkit2gtk-4.1-dev libayatana-appindicator3-dev librsvg2-dev libssl-dev`.

```sh
git clone https://github.com/seam-app/Seam.git
cd Seam

# Run the app
cargo run -p seam-app

# Run only the interface with fake data (no input hooks, no networking)
cargo run -p seam-app --no-default-features --features mock-engine,custom-protocol
```

Build installers:

```sh
cargo install tauri-cli --version "^2" --locked

# Windows: produces target/release/bundle/nsis/Seam_<version>_x64-setup.exe
cd app/src-tauri && cargo tauri build --bundles nsis

# macOS: builds, signs and installs Seam.app, and writes a .dmg to the Desktop
bash scripts/build-macos.sh

# Linux: produces an AppImage, a .deb and an .rpm under target/release/bundle
cd app/src-tauri && cargo tauri build --bundles appimage,deb,rpm
```

There is also a headless command line client:

```sh
cargo run -p seam-daemon --bin seam-cli -- --help
```

How the code is organised is described in [ARCHITECTURE.md](ARCHITECTURE.md).

## Known limitations

- **Linux** is experimental and does less in a Wayland session: see [Linux is experimental](#linux-is-experimental).
- **Elevated windows on Windows.** A Seam that runs as a normal user cannot send input to windows that run as
  Administrator. Run Seam as Administrator if you need that.
- **Windows lock screen and UAC prompts** do not accept remote input.
- Computers must be on the same local network. Seam does not work over the internet.
- Seam runs on computers only: there is no version for phones or tablets.
- Seam does not show or stream a screen: each computer keeps its own monitors.

## Questions

### Does it work over the internet?

No. The computers must be on the same local network, Wi-Fi or Ethernet. Seam has no account and no cloud service in
between, and its ports should not be opened to the internet.

### Is it a KVM switch?

Not quite. Seam is software, sometimes called a software KVM: it lets one mouse and keyboard work on several
computers, with no box and no cables. Unlike a KVM switch it does not switch, share or stream a screen. Each computer
keeps its own monitors, and the mouse moves between them.

### Can I copy and paste between a Mac and a PC?

Yes. Copy text, a picture or files on one computer, move the mouse to the other and paste there. It works in both
directions and between any Windows and macOS computers in the Space.

### Does it work on Linux?

Experimentally, from version 0.8.6, which is still a beta. So far Seam for Linux has been tested by machine only, not
yet on a real Linux desktop. In an X11 session it is built to work in both directions. In a Wayland session other
computers can control the Linux one, but it cannot control them yet. See [Linux is experimental](#linux-is-experimental).

## Security

Every connection is encrypted and authenticated. Joining a Space needs its code and, if you set one, its password. The
Space owner can close joining and remove members. Every computer in a Space is fully trusted: it can use the keyboard,
mouse, clipboard and files of the others. On a network you share with other people, set a password for the Space and
keep "Allow new computers" off when you are not adding one (it turns itself off after a computer joins). Seam is made
for a local network: do not forward its ports on your router or run it on a computer that is reachable directly from
the internet. To report a vulnerability, see [SECURITY.md](SECURITY.md).

## Contributing

Bug reports, ideas and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) first. Changes are listed in
[CHANGELOG.md](CHANGELOG.md).

## License

[MIT](LICENSE)
