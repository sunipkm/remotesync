#!/bin/sh
# Before RemoteSync is removed (not upgraded: dpkg says "upgrade", rpm 1;
# and not replaced by remotesync-cli, which runs the same services: dpkg
# says "remove in-favour remotesync-cli"): stop and disable every user's
# service.
[ "${2:-}" = in-favour ] && exit 0
case "$1" in
remove | 0)
  [ -L /usr/bin/rss ] && rm -f /usr/bin/rss
  if [ -d /run/systemd/system ]; then
    for link in /etc/systemd/system/*.wants/remotesync@*.service; do
      [ -L "$link" ] || continue
      systemctl disable --now "$(basename "$link")" >/dev/null 2>&1 || true
    done
  fi
  ;;
esac
exit 0
