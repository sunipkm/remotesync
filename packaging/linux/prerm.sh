#!/bin/sh
# Before RemoteSync is removed (not upgraded: dpkg says "upgrade", rpm 1):
# stop and disable every user's service.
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
