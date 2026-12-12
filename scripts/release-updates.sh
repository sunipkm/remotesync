#!/usr/bin/env bash
# Signs the update files of a release and writes its latest.json, which
# the app reads (see src-tauri/src/update.rs). Run by CI's release job on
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
# The server's packages (`remotesync-server update` installs them).
srv_x64=$(one "remotesync-server_${version}-1_amd64.deb")
srv_arm=$(one "remotesync-server_${version}-1_arm64.deb")

tauri() { npx --no-install tauri "$@"; }
for f in "$deb" "$rpm" "$app" "$exe" "$srv_x64" "$srv_arm"; do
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
  --argjson srv_x64 "$(entry "$srv_x64")" --argjson srv_arm "$(entry "$srv_arm")" \
  '{version: $version, notes: $notes, pub_date: $date, platforms: {
     "linux-x86_64-deb": $deb, "linux-x86_64-rpm": $rpm,
     "darwin-aarch64-app": $app, "darwin-aarch64": $app,
     "windows-x86_64-nsis": $exe, "windows-x86_64": $exe,
     "server-linux-x86_64": $srv_x64, "server-linux-aarch64": $srv_arm }}' > "$dir/latest.json"
echo "wrote $dir/latest.json"
