#!/usr/bin/env bash
# Builds RemoteSync for macOS (Apple silicon) into dist/: the app as a DMG,
# and the terminal-only client (remotesync-cli), with checksums.
#
#   scripts/build-macos.sh               # tests, then the DMG and the CLI
#   scripts/build-macos.sh --skip-tests
#   scripts/build-macos.sh --install     # ... and replace /Applications/RemoteSync.app
#
# Needs Rust (with `rustup target add aarch64-apple-darwin` on an Intel Mac),
# Node.js 20+ and the Xcode command line tools.
#
# Signing: without Apple credentials the app is ad-hoc signed (see the README).
# With APPLE_CERTIFICATE, APPLE_CERTIFICATE_PASSWORD and APPLE_SIGNING_IDENTITY
# set it's signed with that Developer ID, and with APPLE_ID, APPLE_PASSWORD
# and APPLE_TEAM_ID too it's notarized (Tauri reads these variables).
set -euo pipefail
cd "$(dirname "$0")/.."

install=false; tests=true
for a in "$@"; do
  case "$a" in
    --install) install=true ;;
    --skip-tests) tests=false ;;
    --dmg) ;; # the DMG is always built now; accepted for old habits
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

step() { printf '\n==> %s\n' "$*"; }
target=aarch64-apple-darwin
out="target/$target/release"

step "Frontend"
npm ci --no-audit --no-fund
# The app crate embeds the built frontend, so build it before any cargo step.
npm run build

if $tests; then
  step "Tests"
  npm test
  cargo test --locked --workspace
fi

mkdir -p dist

step "Terminal client"
cargo build --release --locked -p remotesync-cli --target "$target"
cli=remotesync-cli-macos-aarch64
cp "$out/remotesync-cli" "dist/$cli"

step "App and DMG"
npx tauri build --bundles app,dmg --target "$target"
app="$out/bundle/macos/RemoteSync.app"
dmg=$(ls -t "$out"/bundle/dmg/*.dmg | head -1)

# A bare linker signature shows as "damaged" once downloaded: make sure the
# bundle is properly sealed (ad hoc or Developer ID).
step "Checking the signature"
codesign -dv "$app" 2>&1 | grep -E 'Signature|Authority|TeamIdentifier|Sealed' || true
codesign --verify --deep --strict "$app"
cp "$dmg" dist/

step "Checksums"
(
  cd dist
  for f in "$cli" "$(basename "$dmg")"; do
    shasum -a 256 "$f" > "$f.sha256"
    cat "$f.sha256"
  done
)

if $install; then
  step "Installing"
  # Stops the running copy (which keeps running in the tray when closed).
  pkill -x remotesync 2>/dev/null || true
  rm -rf /Applications/RemoteSync.app
  ditto "$app" /Applications/RemoteSync.app
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f /Applications/RemoteSync.app
  echo "Installed /Applications/RemoteSync.app"
fi
echo
echo "Done: $(cd dist && ls -1 | tr '\n' ' ')"
