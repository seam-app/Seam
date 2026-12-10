#!/usr/bin/env bash
# Build Seam.app + Seam.dmg on a Mac (Apple Silicon or Intel).
# Usage:  bash scripts/build-macos.sh            # native arch
#         bash scripts/build-macos.sh universal  # one dmg for Apple Silicon + Intel
#
# Signing:
#   If a code-signing certificate named "$SEAM_MACOS_SIGNING_IDENTITY" (default: "Seam Code Signing")
#   exists in the login/system keychain, Seam.app is signed with it so macOS privacy grants can
#   survive updates and `tccutil reset`
#   is skipped unless SEAM_RESET_TCC=1 is set.
#   Otherwise falls back to ad-hoc signing (`-`) and resets stale TCC entries as before.
#
# Updater bundle:
#   If TAURI_SIGNING_PRIVATE_KEY or TAURI_SIGNING_PRIVATE_KEY_PATH is set, also creates
#   ~/Desktop/Seam_<version>_<arch>.app.tar.gz and its version-bound .sig file.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

VERSION="$(sed -n 's/^[[:space:]]*"version"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$REPO_ROOT/app/src-tauri/tauri.conf.json" | head -n 1)"
if [ -z "$VERSION" ]; then
  echo "Error: could not read version from app/src-tauri/tauri.conf.json" >&2
  exit 1
fi

SIGN_IDENTITY="${SEAM_MACOS_SIGNING_IDENTITY:-Seam Code Signing}"

# 1. Xcode Command Line Tools (clang, codesign, hdiutil)
if ! xcode-select -p >/dev/null 2>&1; then
  echo "Installing Xcode Command Line Tools — confirm the system dialog, then re-run this script."
  xcode-select --install || true
  exit 1
fi

# 2. Rust
if ! command -v cargo >/dev/null 2>&1; then
  [ -f "$HOME/.cargo/env" ] || curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  # shellcheck disable=SC1091
  source "$HOME/.cargo/env"
fi
rustup toolchain install stable --profile minimal >/dev/null

# 3. Tauri CLI
if ! cargo tauri --version >/dev/null 2>&1; then
  cargo install tauri-cli --version "^2.12" --locked
fi

# 4. Build Seam.app once
cd "$REPO_ROOT/app/src-tauri"
# CFBundleVersion has to be numeric, so a beta (X.Y.Z-beta.N) carries X.Y.Z there.
BUNDLE_VERSION_CFG=""
case "$VERSION" in
  *-*)
    BUNDLE_VERSION_CFG="$(mktemp -t seam-bundle-version).json"
    printf '{"bundle":{"macOS":{"bundleVersion":"%s"}}}' "${VERSION%%-*}" > "$BUNDLE_VERSION_CFG"
    ;;
esac
if [ "${1:-}" = "universal" ]; then
  ARCH_LABEL="universal"
  rustup target add aarch64-apple-darwin x86_64-apple-darwin
  cargo tauri build --target universal-apple-darwin --bundles app ${BUNDLE_VERSION_CFG:+--config "$BUNDLE_VERSION_CFG"}
  OUT="$REPO_ROOT/target/universal-apple-darwin/release/bundle"
else
  ARCH_LABEL="$(uname -m)"
  cargo tauri build --bundles app ${BUNDLE_VERSION_CFG:+--config "$BUNDLE_VERSION_CFG"}
  OUT="$REPO_ROOT/target/release/bundle"
fi
[ -z "$BUNDLE_VERSION_CFG" ] || rm -f "$BUNDLE_VERSION_CFG"

APP_PATH="$OUT/macos/Seam.app"
if [ ! -d "$APP_PATH" ]; then
  echo "Error: expected $APP_PATH after cargo tauri build" >&2
  exit 1
fi

# Confirm the packaged app has the purpose string required by Core Audio process taps.
test -n "$(/usr/libexec/PlistBuddy -c 'Print :NSAudioCaptureUsageDescription' "$APP_PATH/Contents/Info.plist")"

# 5. Sign Seam.app with persistent certificate when available, else keep ad-hoc signature.
USED_PERSISTENT_CERT=0
# Omit `-v` because an untrusted self-signed certificate is excluded by `-v` even though `codesign --sign` accepts it.
if security find-identity -p codesigning 2>/dev/null | grep -Fq "\"$SIGN_IDENTITY\""; then
  echo "Signing Seam.app with certificate \"$SIGN_IDENTITY\"..."
  codesign --force --deep --sign "$SIGN_IDENTITY" --timestamp=none "$APP_PATH"
  codesign --verify --deep --strict "$APP_PATH"
  REQ_OUT="$(codesign -d -r- "$APP_PATH" 2>&1)"
  if ! printf '%s\n' "$REQ_OUT" | grep -q 'certificate leaf'; then
    echo "Error: expected certificate-based designated requirement, got:" >&2
    printf '%s\n' "$REQ_OUT" >&2
    exit 1
  fi
  USED_PERSISTENT_CERT=1
else
  echo "Note: code-signing identity \"$SIGN_IDENTITY\" not found in keychain."
  echo "Falling back to ad-hoc signing (-): macOS TCC privacy grants will be reset."
fi

# 6. Build DMG from the signed Seam.app onto ~/Desktop/Seam_<version>.dmg
DMG_DEST="$HOME/Desktop/Seam_${VERSION}.dmg"
mkdir -p "$HOME/Desktop"
DMG_STAGE="$(mktemp -d)"
trap 'rm -rf "$DMG_STAGE"' EXIT
cp -R "$APP_PATH" "$DMG_STAGE/Seam.app"
ln -s /Applications "$DMG_STAGE/Applications"
rm -f "$DMG_DEST"
hdiutil create -volname "Seam" -srcfolder "$DMG_STAGE" -ov -format UDZO "$DMG_DEST" >/dev/null

# 7. Optional local updater archive + signature when Tauri signing key is provided
UPDATER_TARBALL=""
if [ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ] || [ -n "${TAURI_SIGNING_PRIVATE_KEY_PATH:-}" ]; then
  UPDATER_TARBALL="$HOME/Desktop/Seam_${VERSION}_${ARCH_LABEL}.app.tar.gz"
  COPYFILE_DISABLE=1 tar -czf "$UPDATER_TARBALL" -C "$OUT/macos" Seam.app
  cargo tauri signer sign --app-version "$VERSION" "$UPDATER_TARBALL"
fi

# 8. Reset stale TCC entries only on ad-hoc builds (or when explicitly requested via SEAM_RESET_TCC=1)
if [ "$USED_PERSISTENT_CERT" -eq 0 ] || [ "${SEAM_RESET_TCC:-0}" = "1" ]; then
  tccutil reset Accessibility app.seam.desktop >/dev/null 2>&1 || true
  tccutil reset ListenEvent app.seam.desktop >/dev/null 2>&1 || true
  tccutil reset AudioCapture app.seam.desktop >/dev/null 2>&1 || true
fi

# 9. Install into /Applications (replacing any older copy) and launch
killall Seam >/dev/null 2>&1 || true
sleep 1
rm -rf /Applications/Seam.app
cp -R "$APP_PATH" /Applications/
xattr -dr com.apple.quarantine /Applications/Seam.app >/dev/null 2>&1 || true

open /Applications/Seam.app
open -R "$DMG_DEST"

echo
echo "Seam ${VERSION} ready:"
echo "  Installed: /Applications/Seam.app (launched)"
echo "  DMG:       $DMG_DEST (revealed in Finder)"
if [ -n "$UPDATER_TARBALL" ]; then
  echo "  Updater:   $UPDATER_TARBALL (+ .sig)"
fi
if [ "$USED_PERSISTENT_CERT" -eq 1 ]; then
  echo "  Signing:   $SIGN_IDENTITY (persistent certificate)"
else
  echo "  Signing:   ad-hoc (-)"
  echo "  Next:      Grant Accessibility and Input Monitoring in System Settings -> Privacy & Security, then click 'Restart Seam'."
fi
