#!/bin/sh
# After RemoteSync is installed or upgraded: `rss` (the RemoteSync Shell,
# the same program), the virtual keyboard and pointer allowed, and users'
# services and the login-screen helper (root's, where it is on) run the new
# version.
if [ ! -e /usr/bin/rss ] || [ -L /usr/bin/rss ]; then
  ln -sf remotesync /usr/bin/rss
fi
# The virtual keyboard and pointer (60-remotesync-uinput.rules): the module
# now (it loads at boot from then on), and the rule for whoever is signed in.
modprobe uinput >/dev/null 2>&1 || true
if command -v udevadm >/dev/null 2>&1; then
  udevadm control --reload-rules >/dev/null 2>&1 || true
  udevadm trigger --property-match=DEVNAME=/dev/uinput >/dev/null 2>&1 || true
  udevadm settle --timeout=5 >/dev/null 2>&1 || true
fi
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload >/dev/null 2>&1 || true
  systemctl try-restart remotesync-login-screen.service >/dev/null 2>&1 || true
  systemctl try-restart 'remotesync@*.service' >/dev/null 2>&1 || true
fi
exit 0
