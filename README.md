<div align="center">

<img src="app/src-tauri/icons/128x128.png" width="96" alt="Seam logo">

# Seam

**One mouse, one keyboard, one clipboard and one set of speakers across your Windows and macOS computers.**

[![Latest release](https://img.shields.io/github/v/release/seam-app/Seam?label=release)](https://github.com/seam-app/Seam/releases/latest)
[![CI](https://github.com/seam-app/Seam/actions/workflows/ci.yml/badge.svg)](https://github.com/seam-app/Seam/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS-lightgrey)

[Website](https://seam-beta.vercel.app) · [Install](#install) · [Quick start](#quick-start) · [Build from source](#build-from-source) · [Contributing](CONTRIBUTING.md)

<img src="assets/demo.gif" width="640" alt="Animation: the cursor and keyboard move from a Windows PC to a MacBook, an image copied on one is pasted on the other, and the PC's music plays through the speakers by the MacBook">

</div>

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

The one-line commands install the latest release and start Seam, with no security warnings on the way. Running them
again later updates Seam. After the first install Seam updates itself. All computers in a Space should run the same
version.

## What you get

- **One cursor and keyboard.** Push the cursor past the edge of a monitor and it continues on the next computer. The
  keyboard follows it.
- **Clipboard and files.** Copy text, images or files on one computer and paste them on another.
- **Sound where your speakers are.** Play the sound of any computer through another one.
- **Local and encrypted.** No account and no cloud. Computers talk over your local network, encrypted end to end.
- **Free and open source**, under the MIT license.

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

## Manual install

The installers are on the **[Releases page](https://github.com/seam-app/Seam/releases/latest)**:
`Seam_<version>_x64-setup.exe` for Windows, `Seam_<version>_universal.dmg` for macOS.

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

## Stable and Beta

Each computer has an update channel in **Settings → Version**. **Stable**, the default, gets released versions only.
**Beta** also gets test versions before they are released; they may work worse or break. Choose it on every computer in
the Space, at your own risk. Switching back to Stable keeps the installed beta until a newer stable version comes out.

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

## More features

- **Any computer can drive any other.** Arrange every monitor of every computer on a shared canvas. There is no fixed
  "server".
- **Combine devices.** Use the mouse of one computer with the keyboard of another.
- **Files on demand.** A file copy is instant; the transfer starts when you paste.
- **Windows and macOS together.** Modifier keys are mapped between the two layouts.
- **Private by design.** No telemetry. Computers find each other on the local network and talk over encrypted
  connections (Noise protocol, ChaCha20-Poly1305).
- **Built-in updates.** New versions arrive inside the app and install with one click. Updates are signed.
- **Small and native.** Written in Rust with a Tauri interface. The Windows installer is about 5 MB.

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
```

There is also a headless command line client:

```sh
cargo run -p seam-daemon --bin seam-cli -- --help
```

How the code is organised is described in [ARCHITECTURE.md](ARCHITECTURE.md).

## Known limitations

- **Elevated windows on Windows.** A Seam that runs as a normal user cannot send input to windows that run as
  Administrator. Run Seam as Administrator if you need that.
- **Windows lock screen and UAC prompts** do not accept remote input.
- Computers must be on the same local network. Seam does not work over the internet.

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
