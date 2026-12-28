#!/usr/bin/env bash
# Signs the update files of an app release (v* tag) and writes its
# latest.json, which the app (src-tauri/src/update.rs) and `remotesync
# update` (core/src/update/) read. The
# server is released on its own: scripts/release-server.sh. Run by CI's release job on
# the downloaded build outputs; works the same by hand for local signing.
#
#   scripts/release-updates.sh <dir> <tag> <owner/repo> [notes-file]
#
# Needs TAURI_SIGNING_PRIVATE_KEY (the key, or its file) and, if the key
# has one, TAURI_SIGNING_PRIVATE_KEY_PASSWORD. Each signature is bound to
# the version, so an old release can't be offered as a new one.
set -euo pipefail
dir=$1 tag=$2 repo=$3 notes=${4:-}
version=${tag#v}
[ -n "${TAURI_SIGNING_PRIVATE_KEY:-}" ] || { echo "error: TAURI_SIGNING_PRIVATE_KEY isn't set" >&2; exit 1; }
# A file instead of the key itself (signing by hand).
if [ -f "$TAURI_SIGNING_PRIVATE_KEY" ]; then
  export TAURI_SIGNING_PRIVATE_KEY_PATH=$TAURI_SIGNING_PRIVATE_KEY
  unset TAURI_SIGNING_PRIVATE_KEY
fi
export TAURI_SIGNING_PRIVATE_KEY_PASSWORD=${TAURI_SIGNING_PRIVATE_KEY_PASSWORD:-}

# The one file of each kind, for this version.
one() {
  local found
  found=$(find "$dir" -type f -name "$1" ! -name '*.sig' ! -name '*.sha256')
  [ "$(printf '%s\n' "$found" | grep -c .)" = 1 ] ||
    { echo "error: expected one $1 in $dir, found: ${found:-none}" >&2; exit 1; }
  printf '%s\n' "$found"
}
deb=$(one "RemoteSync_${version}_amd64.deb")
rpm=$(one "RemoteSync-${version}-1.x86_64.rpm")
app=$(one "RemoteSync_${version}_aarch64.app.tar.gz")
exe=$(one "RemoteSync_${version}_x64-setup.exe")
# The command line's and the host device's, which `remotesync update` reads
# (core/src/update/). Their signatures state the file's name too.
deb_version=${version/-/\~}
cli_x64_deb=$(one "remotesync-cli_${deb_version}_amd64.deb")
cli_arm_deb=$(one "remotesync-cli_${deb_version}_arm64.deb")
host_deb=$(one "remotesync-host_${deb_version}_amd64.deb")
host_exe=$(one "RemoteSync-Host_${version}_x64-setup.exe")
cli_linux=$(one "remotesync-cli-linux-x86_64")
cli_macos=$(one "remotesync-cli-macos-aarch64")
cli_windows=$(one "remotesync-cli-windows-x86_64.exe")

tauri() { npx --no-install tauri "$@"; }
for f in "$deb" "$rpm" "$app" "$exe" "$cli_x64_deb" "$cli_arm_deb" \
  "$host_deb" "$host_exe" "$cli_linux" "$cli_macos" "$cli_windows"; do
  tauri signer sign --app-version "$version" "$f" >/dev/null
  echo "signed $(basename "$f")"
done

url() { echo "https://github.com/$repo/releases/download/$tag/$(basename "$1")"; }
entry() { jq -n --arg url "$(url "$1")" --rawfile sig "$1.sig" '{url: $url, signature: $sig}'; }
jq -n \
  --arg version "$version" \
  --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --rawfile notes "${notes:-/dev/null}" \
  --argjson deb "$(entry "$deb")" --argjson rpm "$(entry "$rpm")" \
  --argjson app "$(entry "$app")" --argjson exe "$(entry "$exe")" \
  --argjson cli_x64_deb "$(entry "$cli_x64_deb")" --argjson cli_arm_deb "$(entry "$cli_arm_deb")" \
  --argjson host_deb "$(entry "$host_deb")" --argjson host_exe "$(entry "$host_exe")" \
  --argjson cli_linux "$(entry "$cli_linux")" --argjson cli_macos "$(entry "$cli_macos")" \
  --argjson cli_windows "$(entry "$cli_windows")" \
  '{version: $version, notes: $notes, pub_date: $date, platforms: {
     "linux-x86_64-deb": $deb, "linux-x86_64-rpm": $rpm,
     "darwin-aarch64-app": $app, "darwin-aarch64": $app,
     "windows-x86_64-nsis": $exe, "windows-x86_64": $exe,
     "cli-linux-x86_64-deb": $cli_x64_deb, "cli-linux-aarch64-deb": $cli_arm_deb,
     "cli-linux-x86_64": $cli_linux, "cli-darwin-aarch64": $cli_macos,
     "cli-windows-x86_64": $cli_windows,
     "host-linux-x86_64-deb": $host_deb, "host-windows-x86_64-nsis": $host_exe }}' > "$dir/latest.json"
echo "wrote $dir/latest.json"
