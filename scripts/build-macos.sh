#!/usr/bin/env bash
# Builds FileSync.app (and optionally a DMG) with Tauri's bundler.
#
#   scripts/build-macos.sh            # -> target/release/bundle/macos/FileSync.app
#   scripts/build-macos.sh --install  # ... and replace /Applications/FileSync.app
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
app=target/release/bundle/macos/FileSync.app
echo "Built $app"

if $install; then
  # Stops the running copy (which keeps running in the tray when closed).
  pkill -x filesync 2>/dev/null || true
  rm -rf /Applications/FileSync.app
  ditto "$app" /Applications/FileSync.app
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /Applications/FileSync.app
  echo "Installed /Applications/FileSync.app"
fi
