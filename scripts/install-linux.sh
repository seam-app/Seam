#!/usr/bin/env bash
# Installs or updates Seam on Linux from a GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/seam-app/Seam/main/scripts/install-linux.sh | bash
#
# What gets installed depends on the system:
#   Debian, Ubuntu, Mint ...    the .deb package, with apt (asks for the sudo password)
#   Fedora, openSUSE ...        the .rpm package, with dnf or zypper (asks for the sudo password)
#   anything else               the AppImage, into ~/.local/bin, without root
# Set SEAM_INSTALL=appimage, deb or rpm to choose yourself, and SEAM_VERSION=X.Y.Z or
# X.Y.Z-beta.N to install that version instead of the latest release.
#
# Nothing is installed unless the download matches the SHA-256 that the release publishes for
# it in Seam_<version>_linux.sha256. A release without that file, or without exactly one line
# for the download, is refused. The check catches a damaged or swapped download. It is not a
# package signature: it trusts what the project's GitHub release says, the same place this
# script comes from. The packages are not signed for apt or rpm, which is why dnf and zypper
# are told not to look for a signature.
#
# In a Wayland session the other computers can control this one only if Seam may create a
# virtual mouse and keyboard, and allowing that lets every program you run do the same. It is
# off unless you say yes: the script asks, in a Wayland session only. Set SEAM_UDEV_RULE=0
# never to be asked, 1 to allow it without being asked.
set -euo pipefail

REPO="seam-app/Seam"
RELEASES="https://github.com/$REPO/releases"
UDEV_RULE='KERNEL=="uinput", SUBSYSTEM=="misc", TAG+="uaccess", OPTIONS+="static_node=uinput"'
UDEV_RULE_FILE="/etc/udev/rules.d/60-seam-uinput.rules"
WAYLAND_CONTROL="/usr/share/seam/wayland-control.sh"

if [ "$(uname -s)" != "Linux" ]; then
  echo "This installer is for Linux." >&2
  exit 1
fi
if [ "$(uname -m)" != "x86_64" ]; then
  echo "Seam for Linux is built for x86_64 only; this computer is $(uname -m)." >&2
  exit 1
fi

have() { command -v "$1" >/dev/null 2>&1; }

# Only https, also after a redirect.
fetch() { curl --proto '=https' --proto-redir '=https' "$@"; }

KIND="${SEAM_INSTALL:-}"
if [ -z "$KIND" ]; then
  if have dpkg && have apt-get; then
    KIND=deb
  elif have rpm && { have dnf || have zypper; }; then
    KIND=rpm
  else
    KIND=appimage
  fi
fi
case "$KIND" in
  deb | rpm | appimage) ;;
  *) echo "SEAM_INSTALL must be appimage, deb or rpm." >&2; exit 1 ;;
esac

VERSION="${SEAM_VERSION:-}"
if [ -z "$VERSION" ]; then
  echo "Looking up the latest Seam release..."
  # The address that "latest" leads to ends in the tag of the release.
  LATEST="$(fetch -fsSL -o /dev/null -w '%{url_effective}' "$RELEASES/latest")"
  case "$LATEST" in
    "$RELEASES/tag/v"*) VERSION="${LATEST#"$RELEASES/tag/v"}" ;;
    *) echo "Could not find the latest Seam release." >&2; exit 1 ;;
  esac
fi
if ! [[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-beta\.[0-9]+)?$ ]]; then
  echo "'$VERSION' is not a version of Seam." >&2
  exit 1
fi

# The addresses are put together here, from the version alone. Nothing a server answers can
# point the download anywhere else.
case "$KIND" in
  deb) NAME="Seam_${VERSION}_amd64.deb" ;;
  rpm) NAME="Seam_${VERSION}_x86_64.rpm" ;;
  appimage) NAME="Seam_${VERSION}_amd64.AppImage" ;;
esac
BASE="$RELEASES/download/v$VERSION"

if ! SUMS="$(fetch -fsSL "$BASE/Seam_${VERSION}_linux.sha256")"; then
  echo "Seam $VERSION has no Linux packages, or their checksums cannot be read. Nothing was installed." >&2
  exit 1
fi
# Lines are "<sha256>  <file name>". Exactly one line must name the file.
EXPECTED="$(printf '%s\n' "$SUMS" | awk -v name="$NAME" '{ file = $2; sub(/^\*/, "", file) } file == name { print $1 }')"
if ! [[ "$EXPECTED" =~ ^[0-9a-f]{64}$ ]]; then
  echo "The release publishes no usable checksum for $NAME. Nothing was installed." >&2
  exit 1
fi

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT
FILE="$TMP/$NAME"

echo "Downloading $NAME..."
fetch -fL --progress-bar -o "$FILE" "$BASE/$NAME"

ACTUAL="$(sha256sum "$FILE" | awk '{print $1}')"
if [ "$ACTUAL" != "$EXPECTED" ]; then
  echo "The download does not match the release (SHA-256 $ACTUAL, expected $EXPECTED). Nothing was installed." >&2
  exit 1
fi
echo "Download verified."

as_root() {
  if [ "$(id -u)" = "0" ]; then "$@"; else sudo "$@"; fi
}

case "$KIND" in
  deb)
    echo "Installing the package (apt may ask for your password)..."
    # apt reads the file as the _apt user, which cannot enter a private temporary folder.
    chmod 755 "$TMP" && chmod 644 "$FILE"
    as_root apt-get install -y "$FILE"
    ;;
  rpm)
    echo "Installing the package (the system may ask for your password)..."
    # The file was checked against the release above; the package carries no rpm signature.
    if have dnf; then
      as_root dnf install -y --nogpgcheck "$FILE"
    else
      as_root zypper --non-interactive install --allow-unsigned-rpm "$FILE"
    fi
    ;;
  appimage)
    BIN="$HOME/.local/bin"
    APP="$BIN/Seam.AppImage"
    mkdir -p "$BIN" "$HOME/.local/share/applications"
    # Replace in one step, so a running Seam keeps its old file until it restarts.
    install -m 755 "$FILE" "$APP.new"
    mv -f "$APP.new" "$APP"
    cat > "$HOME/.local/share/applications/seam.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=Seam
Comment=One mouse, keyboard, clipboard and sound across your computers
Exec="$APP"
Terminal=false
Categories=Utility;
DESKTOP
    echo "Installed $APP"
    ;;
esac

# The permission Seam needs in a Wayland session. Asked for in such a session only, and "no" is
# the answer unless the person says otherwise.
WAYLAND=0
if [ -n "${WAYLAND_DISPLAY:-}" ] || [ "${XDG_SESSION_TYPE:-}" = "wayland" ]; then
  WAYLAND=1
fi
ANSWER="${SEAM_UDEV_RULE:-}"
if [ ! -e "$UDEV_RULE_FILE" ] && { [ "$WAYLAND" = "1" ] || [ "$ANSWER" = "1" ]; }; then
  if [ -z "$ANSWER" ] && [ -r /dev/tty ]; then
    echo
    echo "This is a Wayland session. The other computers can move the pointer and type on this one"
    echo "only if Seam may create a virtual mouse and keyboard. Allowing that lets every program you"
    echo "run do the same: type and click as you, in any window. It needs your password once and"
    echo "can be taken back at any time."
    printf "Allow it now? [y/N] "
    read -r REPLY < /dev/tty || REPLY=n
    case "$REPLY" in y | Y | yes | Yes) ANSWER=1 ;; *) ANSWER=0 ;; esac
  fi
  if [ "$ANSWER" = "1" ]; then
    if [ -f "$WAYLAND_CONTROL" ]; then
      as_root sh "$WAYLAND_CONTROL" enable
    else
      printf '# Installed by the Seam install script. See the same file in the Seam packages.\n%s\n' "$UDEV_RULE" \
        | as_root tee "$UDEV_RULE_FILE" >/dev/null
      as_root udevadm control --reload-rules || true
      as_root udevadm trigger --action=change --subsystem-match=misc --sysname-match=uinput || true
      echo "Allowed. Log out and in again if Seam still cannot be controlled from the other computers."
    fi
  else
    echo "Not allowed: in this Wayland session the other computers cannot control this one."
    if [ -f "$WAYLAND_CONTROL" ]; then
      echo "To allow it later: sudo sh $WAYLAND_CONTROL enable"
    else
      echo "To allow it later, run this script again."
    fi
  fi
fi

echo "Seam is installed. Start it from the applications menu."
