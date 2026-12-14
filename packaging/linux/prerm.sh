#!/bin/sh
# Runs before the Seam package is removed: take back what "wayland-control.sh enable" gave, so
# that nothing of Seam stays behind. Not on an update: the choice is kept. Never fails the
# removal.
#
# dpkg passes "remove" (or "upgrade"); rpm passes how many copies of the package will remain,
# which is 0 on removal.
case "${1:-}" in
  remove|0)
    sh /usr/share/seam/wayland-control.sh disable >/dev/null 2>&1 || true
    ;;
esac
exit 0
