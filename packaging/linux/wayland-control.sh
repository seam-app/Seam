#!/bin/sh
# Seam: lets the people who sign in at this computer create virtual input devices, or takes
# that away again.
#
#   sudo sh /usr/share/seam/wayland-control.sh enable
#   sudo sh /usr/share/seam/wayland-control.sh disable
#   sh /usr/share/seam/wayland-control.sh status
#
# Seam needs this only in a Wayland session, where a virtual mouse and keyboard are the one way
# another computer of the Space can move the pointer and type here. In an X11 session Seam
# does not use it.
#
# What "enable" gives away: every program run by a person signed in at this computer may then
# type and click as that person, in any window, not only Seam. Wayland otherwise keeps programs
# from doing that. Nothing is enabled until you run this, and removing the Seam package
# disables it again.
set -u

RULE="/etc/udev/rules.d/60-seam-uinput.rules"
SOURCE="$(dirname "$0")/60-seam-uinput.rules"

reload() {
  if command -v udevadm >/dev/null 2>&1; then
    udevadm control --reload-rules >/dev/null 2>&1 || true
    udevadm trigger --action=change --subsystem-match=misc --sysname-match=uinput >/dev/null 2>&1 || true
  fi
}

case "${1:-}" in
  enable)
    install -m 644 "$SOURCE" "$RULE" || exit 1
    reload
    echo "Enabled: people signed in at this computer may create virtual input devices."
    echo "Log out and in again if Seam still cannot be controlled from the other computers."
    ;;
  disable)
    rm -f "$RULE" || exit 1
    # udev takes nothing back from a device whose rule is gone, so the access already given
    # would last until the next start of the computer. Take it back here, then let udev apply
    # whatever other rules on this computer still say about the device.
    if [ -e /dev/uinput ]; then
      if command -v setfacl >/dev/null 2>&1; then
        setfacl -b /dev/uinput 2>/dev/null || true
      elif ls -ld /dev/uinput | cut -c11 | grep -q '+'; then
        # Without setfacl: with access lists on a file its group bits are their upper limit.
        chmod g-rwx /dev/uinput 2>/dev/null || true
      fi
    fi
    reload
    echo "Disabled: only the administrator may create virtual input devices."
    ;;
  status)
    if [ -e "$RULE" ]; then echo "enabled"; else echo "disabled"; fi
    ;;
  *)
    echo "usage: sudo sh $0 enable|disable, or sh $0 status" >&2
    exit 2
    ;;
esac
