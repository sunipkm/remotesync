#!/usr/bin/env bash
# Builds the coordination server and relay (remotesync-server) into dist/,
# with a checksum. By default for Linux aarch64 (the Oracle Ampere A1).
#
#   scripts/build-server.sh                  # tests, then the aarch64 binary
#   scripts/build-server.sh --arch x86_64    # for an x86-64 server instead
#   scripts/build-server.sh --skip-tests
#
# On a machine of the target architecture it's a plain cargo build. Otherwise
# it cross-compiles with `cross` (cargo install cross), which needs Docker or
# Podman; its images use an old glibc, so the binary runs on any current
# distribution.
set -euo pipefail
cd "$(dirname "$0")/.."

arch=aarch64; tests=true
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) arch=${2:?--arch needs aarch64 or x86_64}; shift ;;
    --skip-tests) tests=false ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
case "$arch" in
  aarch64|arm64) arch=aarch64 ;;
  x86_64|amd64) arch=x86_64 ;;
  *) echo "unsupported --arch $arch (aarch64 or x86_64)" >&2; exit 2 ;;
esac

step() { printf '\n==> %s\n' "$*"; }
host=$(uname -m); [ "$host" = arm64 ] && host=aarch64
triple="$arch-unknown-linux-gnu"
name="remotesync-server-linux-$arch"

if $tests; then
  step "Tests (on this machine)"
  cargo test --locked -p remotesync-net -p remotesync-coord -p remotesync-server
fi

step "Building $name"
if [ "$host" = "$arch" ] && [ "$(uname -s)" = Linux ]; then
  cargo build --release --locked -p remotesync-server
  bin=target/release/remotesync-server
else
  command -v cross >/dev/null ||
    { echo "cross not found: cargo install cross (and have Docker or Podman running)" >&2; exit 1; }
  cross build --release --locked -p remotesync-server --target "$triple"
  bin="target/$triple/release/remotesync-server"
fi

mkdir -p dist
cp "$bin" "dist/$name"
if [ "$host" = "$arch" ]; then "./dist/$name" --version; else file "dist/$name" || true; fi
(cd dist && sha256sum "$name" > "$name.sha256" && cat "$name.sha256")
echo
echo "Done: dist/$name (install it as in docs/SERVER.md)"
