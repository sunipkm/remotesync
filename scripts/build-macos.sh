#!/usr/bin/env bash
# Builds RemoteSync for macOS (Apple silicon) into dist/: the app as a DMG,
# the app as a .app.tar.gz (the update file), and the headless client
# (remotesync-cli), with checksums.
#
#   scripts/build-macos.sh               # tests, then the DMG and the CLI
#   scripts/build-macos.sh --skip-tests
#   scripts/build-macos.sh --install     # ... and replace /Applications/RemoteSync.app
#
# Needs Rust (with `rustup target add aarch64-apple-darwin` on an Intel Mac),
# Node.js 20+ and the Xcode command line tools.
#
# Signing: with APPLE_CERTIFICATE (a base64 .p12), APPLE_CERTIFICATE_PASSWORD
# and APPLE_SIGNING_IDENTITY set it's signed with that identity (a Developer
# ID, or a self-signed code-signing certificate), and with APPLE_ID,
# APPLE_PASSWORD and APPLE_TEAM_ID too it's notarized (Tauri reads these
# variables). Without them it uses the certificate in
# ~/.config/remotesync-signing (signing.p12, password) if there is one, else
# signs ad-hoc. Signed with one certificate, every build is the same app to
# macOS, so its permissions (Accessibility, Input Monitoring) survive
# rebuilds and updates; ad-hoc, each build is a new app (see docs/DEVELOPMENT.md).
set -euo pipefail
cd "$(dirname "$0")/.."

install=false; tests=true; keep_old=false
for a in "$@"; do
  case "$a" in
    --install) install=true ;;
    --skip-tests) tests=false ;;
    --keep-old) keep_old=true ;; # keep earlier builds' DMGs and updates in dist/
    --dmg) ;; # the DMG is always built now; accepted for old habits
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

step() { printf '\n==> %s\n' "$*"; }
target=aarch64-apple-darwin
signing="$HOME/.config/remotesync-signing"
if [ -z "${APPLE_CERTIFICATE:-}" ] && [ -f "$signing/signing.p12" ] && [ -f "$signing/password" ]; then
  APPLE_CERTIFICATE=$(base64 -i "$signing/signing.p12")
  APPLE_CERTIFICATE_PASSWORD=$(cat "$signing/password")
  APPLE_SIGNING_IDENTITY=${APPLE_SIGNING_IDENTITY:-RemoteSync Code Signing}
  export APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_SIGNING_IDENTITY
  echo "Signing with \"$APPLE_SIGNING_IDENTITY\" from $signing"
fi
# A certificate that isn't one of Apple's kinds (a self-signed one): Tauri
# only takes "Developer ID Application:" and the like from
# APPLE_CERTIFICATE, so it goes in a keychain of the build's own and Tauri
# signs by name (codesign finds it on the keychain search list).
build_keychain="$HOME/Library/Keychains/remotesync-build.keychain-db"
security delete-keychain "$build_keychain" 2>/dev/null || true
case "${APPLE_SIGNING_IDENTITY:-}" in
  "" | "Developer ID Application:"* | "Apple Development:"* | "Apple Distribution:"* | \
  "Mac Developer:"* | "3rd Party Mac Developer Application:"*) ;;
  *)
    if [ -n "${APPLE_CERTIFICATE:-}" ]; then
      kcpass=$(head -c 18 /dev/urandom | base64)
      security create-keychain -p "$kcpass" "$build_keychain"
      security set-keychain-settings -t 3600 -u "$build_keychain"
      security unlock-keychain -p "$kcpass" "$build_keychain"
      p12=$(mktemp)
      printf '%s' "$APPLE_CERTIFICATE" | base64 --decode > "$p12"
      security import "$p12" -f pkcs12 -k "$build_keychain" -P "$APPLE_CERTIFICATE_PASSWORD" -T /usr/bin/codesign >/dev/null
      rm -f "$p12"
      security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$kcpass" "$build_keychain" >/dev/null
      # On the search list, after the user's own keychains.
      read -r -a keychains <<< "$(security list-keychains -d user | tr -d '"' | tr '\n' ' ')"
      security list-keychains -d user -s "${keychains[@]}" "$build_keychain"
      unset APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD
    fi
    ;;
esac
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
. scripts/neutral-paths.sh

step "Terminal client"
cargo build --release --locked -p remotesync-cli --target "$target"
cli=remotesync-cli-macos-aarch64
cp "$out/remotesync-cli" "dist/$cli"

step "App and DMG"
# The DMG and the app carry this build's own version (see build-linux.sh).
version=$("$out/remotesync-cli" --version | awk '{print $2}')
npx tauri build --bundles app,dmg --target "$target" --config "{\"version\":\"$version\"}"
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
  echo "$info" | grep -qF "Authority=$APPLE_SIGNING_IDENTITY" ||
    fail "APPLE_SIGNING_IDENTITY is \"$APPLE_SIGNING_IDENTITY\" but the app isn't signed with it"
fi
if [ -n "${APPLE_ID:-}" ]; then
  xcrun stapler validate "$inner" || fail "no notarization ticket stapled to the app"
  gk=$(spctl --assess --type execute -vv "$inner" 2>&1) || true
  echo "$gk"
  echo "$gk" | grep -q 'source=Notarized Developer ID' ||
    fail "Gatekeeper doesn't accept the app as notarized"
  echo "Notarized and stapled."
elif [ -n "${APPLE_SIGNING_IDENTITY:-}" ]; then
  echo "Signed with \"$APPLE_SIGNING_IDENTITY\", not notarized (no APPLE_ID): Gatekeeper will still ask."
else
  echo "Ad-hoc signed: allow it under Privacy & Security on first open."
fi
# Mounted, Launch Services took note of this copy: forget it (with stray
# copies about, launchd can lose the installed app's background agent).
lsregister=/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister
"$lsregister" -u "$inner" 2>/dev/null || true
hdiutil detach -quiet "$mnt"
trap - EXIT
security delete-keychain "$build_keychain" 2>/dev/null || true
# Only this build's DMG and update (and their checksums) in dist/.
$keep_old || rm -f dist/RemoteSync_*.dmg dist/RemoteSync_*.dmg.sha256 \
  dist/RemoteSync_*.app.tar.gz dist/RemoteSync_*.app.tar.gz.sha256
cp "$dmg" dist/

# The update file: the app itself, gzipped (the updater swaps it in place).
# COPYFILE_DISABLE: no AppleDouble ._ files in the archive.
version=$(basename "$dmg" | sed -E 's/^RemoteSync_([^_]+)_.*/\1/')
update="RemoteSync_${version}_aarch64.app.tar.gz"
COPYFILE_DISABLE=1 tar -czf "dist/$update" -C "$(dirname "$app")" RemoteSync.app
# Nor the build's own copy: the installed app is the one to launch.
"$lsregister" -u "$app" 2>/dev/null || true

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
  # Stops the background agent first, the launchd way: killed, launchd
  # would start it again from the new app under the old build's code
  # requirement, and macOS would kill it ("crashed"). The new app registers
  # it again as it starts. Then the running app (it stays in the tray).
  launchctl bootout "gui/$(id -u)/com.sunipkm.remotesync.agent" 2>/dev/null || true
  launchctl bootout "gui/$(id -u)/com.sunipkm.remotesync.daemon" 2>/dev/null || true
  pkill -x remotesync 2>/dev/null || true
  rm -rf /Applications/RemoteSync.app
  ditto "$app" /Applications/RemoteSync.app
  "$lsregister" -f /Applications/RemoteSync.app
  echo "Installed /Applications/RemoteSync.app"
fi
echo
echo "Done: $(cd dist && ls -1 | tr '\n' ' ')"
