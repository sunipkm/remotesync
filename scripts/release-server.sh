#!/usr/bin/env bash
# Signs the packages of a server release (server-v* tag) and writes its
# server.json, which `remotesync-server update` and the server's daily
# check read (see server/src/update.rs). Run by CI's server-release job on
# the downloaded build outputs; works the same by hand for local signing.
#
#   scripts/release-server.sh <dir> <tag> <owner/repo> [notes-file]
#
# Needs TAURI_SIGNING_PRIVATE_KEY (the key, or its file) and, if the key
# has one, TAURI_SIGNING_PRIVATE_KEY_PASSWORD: the same updater key as the
# apps'. Each signature is bound to the version, so an old release can't be
# offered as a new one.
set -euo pipefail
dir=$1 tag=$2 repo=$3 notes=${4:-}
version=${tag#server-v}
[ "$version" != "$tag" ] || { echo "error: $tag isn't a server-v<version> tag" >&2; exit 1; }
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
# The packages' version is the tag's, as Debian writes it (see build-server.sh).
deb_version=${version/-/\~}
x64=$(one "remotesync-server_${deb_version}_amd64.deb")
arm=$(one "remotesync-server_${deb_version}_arm64.deb")

tauri() { npx --no-install tauri "$@"; }
for f in "$x64" "$arm"; do
  tauri signer sign --app-version "$version" "$f" >/dev/null
  echo "signed $(basename "$f")"
done

url() { echo "https://github.com/$repo/releases/download/$tag/$(basename "$1")"; }
entry() { jq -n --arg url "$(url "$1")" --rawfile sig "$1.sig" '{url: $url, signature: $sig}'; }
jq -n \
  --arg version "$version" \
  --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  --rawfile notes "${notes:-/dev/null}" \
  --argjson x64 "$(entry "$x64")" --argjson arm "$(entry "$arm")" \
  '{version: $version, notes: $notes, pub_date: $date, platforms: {
     "server-linux-x86_64": $x64, "server-linux-aarch64": $arm }}' > "$dir/server.json"
echo "wrote $dir/server.json"
