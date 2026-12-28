#!/usr/bin/env bash
# Builds the coordination server and relay (remotesync-server) into dist/:
# the Debian/Ubuntu package and the bare binary, with checksums. By default
# for Linux aarch64 (the Oracle Ampere A1).
#
#   scripts/build-server.sh                  # tests, then the aarch64 .deb and binary
#   scripts/build-server.sh --arch x86_64    # for an x86-64 server instead
#   scripts/build-server.sh --skip-tests
#   scripts/build-server.sh --no-deb         # just the binary
#   scripts/build-server.sh --keep-old       # keep earlier builds' packages in dist/
#
# The .deb needs cargo-deb (cargo install cargo-deb).
# Builds with `cross` (cargo install cross; needs Docker or Podman) in an
# image with an old glibc (Cross.toml), so the binary runs on Ubuntu 22.04
# and later whatever this machine runs. Without cross, on a machine of the
# target architecture, it's a plain cargo build, which needs this machine's
# glibc or newer.
set -euo pipefail
cd "$(dirname "$0")/.."

arch=aarch64; tests=true; deb=true; keep_old=false
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) arch=${2:?--arch needs aarch64 or x86_64}; shift ;;
    --skip-tests) tests=false ;;
    --no-deb) deb=false ;;
    --keep-old) keep_old=true ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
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
# The build's version and commit (server/build.rs): computed here, as
# cross's container may not have git (Cross.toml passes them in).
if [ -z "${REMOTESYNC_VERSION:-}" ] && git rev-parse HEAD >/dev/null 2>&1; then
  eval "$(scripts/build-version.sh server-v)"
fi
host=$(uname -m); [ "$host" = arm64 ] && host=aarch64
triple="$arch-unknown-linux-gnu"
name="remotesync-server-linux-$arch"

if $tests; then
  if $deb && ! cargo deb --version >/dev/null 2>&1; then
  echo "cargo-deb not found: cargo install cargo-deb (or use --no-deb)" >&2; exit 1
fi

step "Tests (on this machine)"
  cargo test --locked -p remotesync-net -p remotesync-coord -p remotesync-server
fi

. scripts/neutral-paths.sh
step "Building $name"
if command -v cross >/dev/null; then
  # Its own target dir: objects built against this machine's glibc mustn't
  # be reused.
  cross build --release --locked -p remotesync-server --target "$triple" --target-dir target/cross
  bin="target/cross/$triple/release/remotesync-server"
  deb_target=(--target "$triple")
  export CARGO_TARGET_DIR=target/cross   # where cargo-deb finds it
elif [ "$host" = "$arch" ] && [ "$(uname -s)" = Linux ]; then
  echo "(no cross: building natively; the binary needs this machine's glibc or newer)"
  cargo build --release --locked -p remotesync-server
  bin=target/release/remotesync-server
  deb_target=()
else
  echo "cross not found: cargo install cross (and have Docker or Podman running)" >&2; exit 1
fi

mkdir -p dist
cp "$bin" "dist/$name"
if [ "$host" = "$arch" ]; then "./dist/$name" --version; else file "dist/$name" || true; fi
glibc=$(objdump -T "dist/$name" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1 || true)
echo "needs ${glibc:-glibc ?} (the .deb declares libc6 >= 2.31)"
files=("$name")
if $deb; then
  step "Man pages and completions"
  # From the commands' definitions: the built binary if it runs here, else
  # a build for this machine (the definitions are the same).
  rm -rf target/gen-server
  if [ "$host" = "$arch" ]; then
    "./dist/$name" gen-docs target/gen-server
  else
    env -u CARGO_TARGET_DIR cargo run -q --release --locked -p remotesync-server -- gen-docs target/gen-server
  fi
  step "Package"
  # Already built (and stripped) above.
  # Only this build's package for this architecture (and its checksum).
  if ! $keep_old; then
    case "$arch" in aarch64) debarch=arm64 ;; *) debarch=amd64 ;; esac
    rm -f dist/remotesync-server_*_"$debarch".deb dist/remotesync-server_*_"$debarch".deb.sha256
  fi
  # The package's version is the build's, from the server-v tags (as a
  # Debian version: ~ before a pre-release or dev part, so it sorts first).
  deb_version=()
  [ -n "${REMOTESYNC_VERSION:-}" ] && deb_version=(--deb-version "${REMOTESYNC_VERSION/-/\~}")
  pkg=$(cargo deb -p remotesync-server --no-build --no-strip "${deb_version[@]}" "${deb_target[@]}" --output dist/ | tail -1)
  files+=("$(basename "$pkg")")
fi
(cd dist && for f in "${files[@]}"; do sha256sum "$f" > "$f.sha256"; cat "$f.sha256"; done)
echo
echo "Done: ${files[*]/#/dist/} (see docs/SERVER.md)"
