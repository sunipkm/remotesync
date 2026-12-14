#!/usr/bin/env bash
# Builds RemoteSync for macOS (Apple silicon) into dist/: the app as a DMG,
# the app as a .app.tar.gz (the update file), and the terminal-only client
# (remotesync-cli), with checksums.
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
# The macOS every step builds for: `tauri build` sets this from the bundle's
# minimumSystemVersion, so the cargo steps set it too. Otherwise the crates
# that compile C rebuild (with everything above them) each time it changes
# between steps, and the CLI would target a different macOS than the app.
MACOSX_DEPLOYMENT_TARGET=$(node -p 'require("./src-tauri/tauri.conf.json").bundle.macOS.minimumSystemVersion')
export MACOSX_DEPLOYMENT_TARGET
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

# Check the copy that ships: the app inside the DMG. A bare linker signature
# (no sealed resources) shows as "damaged" once downloaded. With a Developer
# ID it must be signed with it, and with an Apple ID notarized and stapled:
# missing or wrong credentials fail the build rather than ship quietly.
step "Checking the app in the DMG"
fail() { echo "error: $*" >&2; exit 1; }
mnt=$(mktemp -d)
hdiutil attach -nobrowse -readonly -noverify -mountpoint "$mnt" "$dmg" >/dev/null
trap 'hdiutil detach -quiet "$mnt" 2>/dev/null || true' EXIT
inner="$mnt/RemoteSync.app"
[ -d "$inner" ] || fail "no RemoteSync.app in $(basename "$dmg")"
info=$(codesign -dvv "$inner" 2>&1)
echo "$info" | grep -E 'Signature|Authority|TeamIdentifier|Sealed|flags' || true
codesign --verify --deep --strict "$inner"
if echo "$info" | grep -q 'linker-signed' || echo "$info" | grep -q 'Sealed Resources=none'; then
  fail "the app has only a linker signature (it would show as damaged)"
fi
if [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  echo "$info" | grep -q 'Authority=Developer ID Application' ||
    fail "APPLE_SIGNING_IDENTITY is set but the app isn't signed with a Developer ID"
fi
if [ -n "${APPLE_ID:-}" ]; then
  xcrun stapler validate "$inner" || fail "no notarization ticket stapled to the app"
  gk=$(spctl --assess --type execute -vv "$inner" 2>&1) || true
  echo "$gk"
  echo "$gk" | grep -q 'source=Notarized Developer ID' ||
    fail "Gatekeeper doesn't accept the app as notarized"
  echo "Notarized and stapled."
elif [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  echo "Developer ID signed, not notarized (no APPLE_ID): Gatekeeper will still ask."
else
  echo "Ad-hoc signed: allow it under Privacy & Security on first open."
fi
hdiutil detach -quiet "$mnt"
trap - EXIT
cp "$dmg" dist/

# The update file: the app itself, gzipped (the updater swaps it in place).
# COPYFILE_DISABLE: no AppleDouble ._ files in the archive.
version=$(basename "$dmg" | sed -E 's/^RemoteSync_([^_]+)_.*/\1/')
update="RemoteSync_${version}_aarch64.app.tar.gz"
COPYFILE_DISABLE=1 tar -czf "dist/$update" -C "$(dirname "$app")" RemoteSync.app

step "Checksums"
(
  cd dist
  for f in "$cli" "$(basename "$dmg")" "$update"; do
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
