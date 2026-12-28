#!/usr/bin/env bash
# Builds the host device's package (remotesync-host) into dist/, with its
# checksum: the program as `remotesync` with `rss`, the host device's unit,
# the login-screen helper and the virtual keyboard and pointer. Built on
# this machine, for its architecture, against its GStreamer: the package
# needs this machine's distribution release or a later one.
#
#   scripts/build-host.sh                   # tests, then the .deb
#   scripts/build-host.sh --skip-tests
#   scripts/build-host.sh --keep-old        # keep earlier builds' packages in dist/
#
# Needs cargo-deb (cargo install cargo-deb) and GStreamer's development
# packages (libgstreamer1.0-dev, libgstreamer-plugins-base1.0-dev).
set -euo pipefail
cd "$(dirname "$0")/.."

tests=true; keep_old=false
while [ $# -gt 0 ]; do
  case "$1" in
    --skip-tests) tests=false ;;
    --keep-old) keep_old=true ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
[ "$(uname -s)" = Linux ] || { echo "builds on Linux only" >&2; exit 1; }
cargo deb --version >/dev/null 2>&1 || { echo "cargo-deb not found: cargo install cargo-deb" >&2; exit 1; }
debarch=$(dpkg --print-architecture)

step() { printf '\n==> %s\n' "$*"; }
if [ -z "${REMOTESYNC_VERSION:-}" ] && git rev-parse HEAD >/dev/null 2>&1; then
  eval "$(scripts/build-version.sh v)"
fi

if $tests; then
  step "Tests (on this machine)"
  cargo test --locked -p remotesync-coord -p remotesync-core -p remotesync-host
  cargo test --locked -p remotesync-desktop --no-default-features
fi

. scripts/neutral-paths.sh
# Alone: with the app in the same build, the desktop crate's viewer (GTK)
# would come back through feature unification.
step "Building remotesync-host"
cargo build --release --locked -p remotesync-host
bin=target/release/remotesync-host
"$bin" --version

step "Package"
mkdir -p dist
$keep_old || rm -f dist/remotesync-host_*_"$debarch".deb dist/remotesync-host_*_"$debarch".deb.sha256
version=${REMOTESYNC_VERSION:-$("$bin" --version | awk '{print $2}')}
# As a Debian version: ~ before a pre-release or dev part, so it sorts first.
pkg=$(cargo deb -p remotesync-host --no-build --deb-version "${version/-/\~}" --output dist/ | tail -1)
(cd dist && sha256sum "$(basename "$pkg")" > "$(basename "$pkg").sha256" && cat "$(basename "$pkg").sha256")
echo
echo "Done: $pkg"
