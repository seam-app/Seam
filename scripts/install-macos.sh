#!/usr/bin/env bash
# Installs or updates Seam on macOS from the latest GitHub release.
#
#   curl -fsSL https://raw.githubusercontent.com/seam-app/Seam/main/scripts/install-macos.sh | bash
#
# A download made by curl is not quarantined, so macOS does not block the first launch.
# The download is checked against the SHA-256 that GitHub records for the release file, so a
# damaged or swapped download is not installed. This does not replace a code signature: it
# trusts what the project's GitHub release says.
# Set SEAM_RESET_PERMISSIONS=1 to clear Seam's privacy permissions and grant them again.
set -euo pipefail

REPO="seam-app/Seam"
APP="/Applications/Seam.app"
BUNDLE_ID="app.seam.desktop"

if [ "$(uname -s)" != "Darwin" ]; then
  echo "This installer is for macOS." >&2
  exit 1
fi

echo "Looking up the latest Seam release..."
RELEASE="$(curl -fsSL "https://api.github.com/repos/$REPO/releases/latest")"
URL="$(printf '%s\n' "$RELEASE" \
  | grep -o '"browser_download_url": *"[^"]*\.dmg"' | head -n 1 | sed 's/.*"\(https[^"]*\)"/\1/')"
# Each file's "digest": "sha256:<hex>" comes before its download URL; "name" starts a new file.
# One field per line first: the API answers on a single line to some clients.
EXPECTED="$(printf '%s\n' "$RELEASE" | tr ',' '\n' | awk '
  /"name": *"/ { digest = "" }
  /"digest": *"sha256:/ { digest = $0; sub(/.*sha256:/, "", digest); sub(/".*/, "", digest) }
  /"browser_download_url": *"[^"]*\.dmg"/ { print digest; exit }')"
if [ -z "$URL" ]; then
  echo "Could not find a macOS disk image in the latest release." >&2
  exit 1
fi

TMP="$(mktemp -d)"
MOUNT="$TMP/mount"
cleanup() {
  hdiutil detach "$MOUNT" -quiet >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
trap cleanup EXIT

echo "Downloading $(basename "$URL")..."
curl -fL --progress-bar -o "$TMP/Seam.dmg" "$URL"

if [ -n "$EXPECTED" ]; then
  ACTUAL="$(shasum -a 256 "$TMP/Seam.dmg" | awk '{print $1}')"
  if [ "$ACTUAL" != "$EXPECTED" ]; then
    echo "The download does not match the release (SHA-256 $ACTUAL, expected $EXPECTED). Nothing was installed." >&2
    exit 1
  fi
  echo "Download verified."
else
  echo "This release has no recorded checksum; the download was not verified."
fi

# Permissions granted to a copy with a different signature (versions before 0.8) look enabled
# in System Settings but do not work. Clear them so macOS asks again.
RESET="${SEAM_RESET_PERMISSIONS:-0}"
if [ -d "$APP" ] && ! codesign -d -r- "$APP" 2>&1 | grep -q 'certificate leaf'; then
  RESET=1
fi

osascript -e 'tell application id "'"$BUNDLE_ID"'" to quit' >/dev/null 2>&1 || true
sleep 1
pkill -f "$APP/Contents/MacOS/" >/dev/null 2>&1 || true

mkdir -p "$MOUNT"
hdiutil attach "$TMP/Seam.dmg" -nobrowse -readonly -mountpoint "$MOUNT" -quiet
if [ ! -d "$MOUNT/Seam.app" ]; then
  echo "The disk image does not contain Seam.app." >&2
  exit 1
fi

echo "Installing to $APP..."
rm -rf "$APP"
ditto "$MOUNT/Seam.app" "$APP"
xattr -dr com.apple.quarantine "$APP" >/dev/null 2>&1 || true

if [ "$RESET" = "1" ]; then
  for service in Accessibility ListenEvent AudioCapture; do
    tccutil reset "$service" "$BUNDLE_ID" >/dev/null 2>&1 || true
  done
  echo "Privacy permissions were reset. Seam will ask for them again."
fi

open "$APP"
echo "Seam is installed and running."
