#!/usr/bin/env bash
# Collects what `cargo tauri build --bundles appimage,deb,rpm` produced, gives the files the names
# a release uses, checks them and signs them for the updater.
#
#   bash scripts/linux-release-artifacts.sh <bundle-dir> <dist-dir> <version>
#
#   <bundle-dir>   target/release/bundle
#   <dist-dir>     receives Seam_<version>_amd64.AppImage, Seam_<version>_amd64.deb,
#                  Seam_<version>_x86_64.rpm, a .sig next to each, and
#                  Seam_<version>_linux.sha256, which the install script checks a download against
#
# Needs TAURI_SIGNING_PRIVATE_KEY (and TAURI_SIGNING_PRIVATE_KEY_PASSWORD) in the environment,
# and the tools `cargo tauri`, `dpkg-deb`, `rpm` and `file`. Used by the Release workflow and by
# the "Linux package" workflow, so both name, check and sign in exactly the same way.
set -euo pipefail

BUNDLE="${1:?bundle directory}"
DIST="${2:?dist directory}"
VERSION="${3:?version}"
HERE="$(cd "$(dirname "$0")" && pwd)"

fail() {
  echo "::error::$*" >&2
  exit 1
}

# The single file matching a pattern; anything else is an error.
only() {
  local matches=()
  shopt -s nullglob
  matches=($1)
  shopt -u nullglob
  [ "${#matches[@]}" = 1 ] || fail "expected exactly one file matching $1, found ${#matches[@]}"
  printf '%s\n' "${matches[0]}"
}

[ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ] || fail "TAURI_SIGNING_PRIVATE_KEY is missing."
mkdir -p "$DIST"

APPIMAGE="$DIST/Seam_${VERSION}_amd64.AppImage"
DEB="$DIST/Seam_${VERSION}_amd64.deb"
RPM="$DIST/Seam_${VERSION}_x86_64.rpm"
cp "$(only "$BUNDLE/appimage/*.AppImage")" "$APPIMAGE"
cp "$(only "$BUNDLE/deb/*.deb")" "$DEB"
cp "$(only "$BUNDLE/rpm/*.rpm")" "$RPM"
chmod 755 "$APPIMAGE"

# The updater replaces the running AppImage with this file as it is, so it must be the program
# itself and not an archive of it.
file -b "$APPIMAGE" | grep '^ELF 64-bit' >/dev/null || fail "the AppImage is not an x86-64 program: $(file -b "$APPIMAGE")"

# The version the package managers see. For a beta it is "X.Y.Z~beta.N" in both packages, so
# that the release that follows is an upgrade: see linux-deb-version.sh.
PACKAGE_VERSION="$(bash "$HERE/linux-deb-version.sh" "$DEB" "$VERSION")"
DEB_VERSION="$(dpkg-deb --field "$DEB" Version)"
RPM_VERSION="$(rpm -qp --queryformat '%{VERSION}' "$RPM")"
[ "$DEB_VERSION" = "$PACKAGE_VERSION" ] || fail "the .deb says version '$DEB_VERSION', expected '$PACKAGE_VERSION'"
[ "$RPM_VERSION" = "$PACKAGE_VERSION" ] || fail "the .rpm says version '$RPM_VERSION', expected '$PACKAGE_VERSION'"

# Both packages carry the program, its menu entry, and the udev rule switched off together with
# the script that switches it on. Nothing may put the rule where udev reads it, and removing
# the package takes it away again.
# Full paths, one per line, the same way for both packages.
DEB_FILES="$(dpkg-deb --fsys-tarfile "$DEB" | tar -t | sed -e 's|^\./||' -e 's|^|/|')"
RPM_FILES="$(rpm -qpl "$RPM")"
for wanted in "/usr/bin/seam-app" "/usr/share/seam/60-seam-uinput.rules" "/usr/share/seam/wayland-control.sh" "/usr/share/applications/"; do
  printf '%s\n' "$DEB_FILES" | grep -F "$wanted" >/dev/null || fail "the .deb has no $wanted"
  printf '%s\n' "$RPM_FILES" | grep -F "$wanted" >/dev/null || fail "the .rpm has no $wanted"
done
for unwanted in '^/etc/' '/udev/rules[.]d/'; do
  if printf '%s\n' "$DEB_FILES" | grep "$unwanted" >/dev/null; then fail "the .deb installs a file matching $unwanted"; fi
  if printf '%s\n' "$RPM_FILES" | grep "$unwanted" >/dev/null; then fail "the .rpm installs a file matching $unwanted"; fi
done
dpkg-deb --info "$DEB" prerm | grep 'wayland-control.sh disable' >/dev/null || fail "the .deb does not take the udev rule away when it is removed"
rpm -qp --scripts "$RPM" | grep 'wayland-control.sh disable' >/dev/null || fail "the .rpm does not take the udev rule away when it is removed"
if dpkg-deb --info "$DEB" postinst >/dev/null 2>&1; then fail "the .deb runs a script after installing; nothing may be switched on by installing"; fi
echo "deb depends on: $(dpkg-deb --field "$DEB" Depends)"
echo "rpm is: $(rpm -qp --queryformat '%{NAME} %{VERSION} %{RELEASE} %{ARCH}' "$RPM")"
echo "rpm requires: $(rpm -qp --requires "$RPM" | tr '\n' ' ')"

for artifact in "$APPIMAGE" "$DEB" "$RPM"; do
  rm -f "$artifact.sig"
  cargo tauri signer sign --app-version "$VERSION" "$artifact"
  [ -s "$artifact.sig" ] || fail "no signature was written for $artifact"
  # The updater refuses an update whose signature does not name the version it announces.
  tr -d '\r\n' < "$artifact.sig" | base64 -d | grep -F "version:${VERSION}" >/dev/null \
    || fail "the signature of $artifact does not carry version:${VERSION}"
done

# What the install script checks a download against.
(cd "$DIST" && sha256sum "$(basename "$APPIMAGE")" "$(basename "$DEB")" "$(basename "$RPM")" > "Seam_${VERSION}_linux.sha256")

ls -l "$DIST"
