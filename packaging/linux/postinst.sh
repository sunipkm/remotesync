#!/bin/sh
# After RemoteSync is installed or upgraded: users' services run the new
# version.
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload >/dev/null 2>&1 || true
  systemctl try-restart 'remotesync@*.service' >/dev/null 2>&1 || true
fi
exit 0
