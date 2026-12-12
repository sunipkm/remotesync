#!/usr/bin/env bash
# Builds RemoteSync.app (and optionally a DMG) with Tauri's bundler.
#
#   scripts/build-macos.sh            # -> target/release/bundle/macos/RemoteSync.app
#   scripts/build-macos.sh --install  # ... and replace /Applications/RemoteSync.app
#   scripts/build-macos.sh --dmg      # ... and build the DMG too
set -euo pipefail
cd "$(dirname "$0")/.."

install=false; bundles=app
for a in "$@"; do
  case "$a" in
    --install) install=true ;;
    --dmg) bundles=app,dmg ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

npm ci --no-audit --no-fund
npx tauri build --bundles "$bundles"
app=target/release/bundle/macos/RemoteSync.app
echo "Built $app"

if $install; then
  # Stops the running copy (which keeps running in the tray when closed).
  pkill -x remotesync 2>/dev/null || true
  rm -rf /Applications/RemoteSync.app
  ditto "$app" /Applications/RemoteSync.app
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /Applications/RemoteSync.app
  echo "Installed /Applications/RemoteSync.app"
fi
