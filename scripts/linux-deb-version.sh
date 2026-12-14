#!/usr/bin/env bash
# Gives a .deb built by `cargo tauri build` the version that Debian's tools put in the right
# order, and prints that version.
#
#   bash scripts/linux-deb-version.sh <file.deb> <version>
#
# The bundler writes Seam's version into the package as it is. For a beta that is
# "X.Y.Z-beta.N", which dpkg reads as revision "beta.N" of X.Y.Z and so as NEWER than X.Y.Z:
# apt would call the step from the last beta to the release a downgrade and refuse it. Debian's
# way to say "before X.Y.Z" is "X.Y.Z~beta.N". The .rpm needs nothing: the bundler already
# writes "X.Y.Z~beta.N" there, and rpm orders it the same way.
#
# Only the Version field changes. The script proves it: every other control file and the list
# of files (type, mode, owner, size, name) must be the same before and after.
set -euo pipefail

DEB="${1:?the .deb}"
VERSION="${2:?version}"

fail() {
  echo "::error::$*" >&2
  exit 1
}

PACKAGE_VERSION="$(printf '%s' "$VERSION" | sed 's/-beta\./~beta./')"
CURRENT="$(dpkg-deb --field "$DEB" Version)"
if [ "$CURRENT" = "$PACKAGE_VERSION" ]; then
  echo "$PACKAGE_VERSION"
  exit 0
fi
[ "$CURRENT" = "$VERSION" ] || fail "$DEB says version '$CURRENT', expected '$VERSION' or '$PACKAGE_VERSION'"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# Type and mode, owner, size and name of everything in a package, without the dates.
listing() {
  dpkg-deb --fsys-tarfile "$1" | tar -tv --numeric-owner | awk '{ name = $6; sub(/^\.\//, "", name); sub(/\/$/, "", name); if (name != "" && name != ".") print $1, $2, $3, name, $7, $8 }' | sort
}

dpkg-deb --raw-extract "$DEB" "$WORK/root"
sed -i "s/^Version: .*/Version: $PACKAGE_VERSION/" "$WORK/root/DEBIAN/control"
# gzip, as the bundler packs it: every dpkg reads it. Ubuntu's own default is a format that
# older Debian cannot open.
dpkg-deb --root-owner-group -Zgzip --build "$WORK/root" "$WORK/new.deb" >/dev/null

dpkg-deb --control "$DEB" "$WORK/control-before"
dpkg-deb --control "$WORK/new.deb" "$WORK/control-after"
sed -i '/^Version: /d' "$WORK/control-before/control" "$WORK/control-after/control"
diff -r "$WORK/control-before" "$WORK/control-after" >&2 || fail "the control files of $DEB changed in more than the version"
diff <(listing "$DEB") <(listing "$WORK/new.deb") >&2 || fail "the files of $DEB changed while its version was rewritten"
[ "$(dpkg-deb --field "$WORK/new.deb" Version)" = "$PACKAGE_VERSION" ] || fail "the version of $DEB was not rewritten"

cp "$WORK/new.deb" "$DEB"
echo "$PACKAGE_VERSION"
