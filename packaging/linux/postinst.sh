#!/bin/sh
# After RemoteSync is installed or upgraded: `rss` (the RemoteSync shell,
# the same program), and users' services run the new version.
if [ ! -e /usr/bin/rss ] || [ -L /usr/bin/rss ]; then
  ln -sf remotesync /usr/bin/rss
fi
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload >/dev/null 2>&1 || true
  systemctl try-restart 'remotesync@*.service' >/dev/null 2>&1 || true
fi
exit 0
