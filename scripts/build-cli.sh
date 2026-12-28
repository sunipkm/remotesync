#!/usr/bin/env bash
# Builds the headless client (remotesync-cli) as a Debian/Ubuntu
# package into dist/, with its checksum: the command line as `remotesync`
# with `rss`, the per-user service, man pages and completions. For Debian 12
# and 13, Ubuntu 22.04 and later. By default for this machine's architecture.
#
#   scripts/build-cli.sh                    # tests, then the .deb
#   scripts/build-cli.sh --arch aarch64     # for arm64 (a Raspberry Pi, say)
#   scripts/build-cli.sh --skip-tests
#   scripts/build-cli.sh --keep-old         # keep earlier builds' packages in dist/
#   scripts/build-cli.sh --built            # package target/release/remotesync-cli as it is
#
# Needs cargo-deb (cargo install cargo-deb), and `cross` (cargo install
# cross; needs Docker or Podman), which builds in an image with an old glibc
# (Cross.toml) whatever this machine runs. Without cross, on a machine of
# the target architecture, it's a plain cargo build, which needs this
# machine's glibc or newer.
set -euo pipefail
cd "$(dirname "$0")/.."

host=$(uname -m); [ "$host" = arm64 ] && host=aarch64
arch=$host; tests=true; keep_old=false; built=false
while [ $# -gt 0 ]; do
  case "$1" in
    --arch) arch=${2:?--arch needs aarch64 or x86_64}; shift ;;
    --skip-tests) tests=false ;;
    --keep-old) keep_old=true ;;
    --built) built=true; tests=false ;;
    -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
case "$arch" in
  aarch64|arm64) arch=aarch64; debarch=arm64 ;;
  x86_64|amd64) arch=x86_64; debarch=amd64 ;;
  *) echo "unsupported --arch $arch (aarch64 or x86_64)" >&2; exit 2 ;;
esac
cargo deb --version >/dev/null 2>&1 || { echo "cargo-deb not found: cargo install cargo-deb" >&2; exit 1; }

step() { printf '\n==> %s\n' "$*"; }
# The build's version and commit (cli/build.rs): computed here, as cross's
# container may not have git (Cross.toml passes them in).
if [ -z "${REMOTESYNC_VERSION:-}" ] && git rev-parse HEAD >/dev/null 2>&1; then
  eval "$(scripts/build-version.sh v)"
fi
triple="$arch-unknown-linux-gnu"

if $tests; then
  step "Tests (on this machine)"
  cargo test --locked -p remotesync-net -p remotesync-coord -p remotesync-core -p remotesync-cli
fi

. scripts/neutral-paths.sh
if $built; then
  [ "$host" = "$arch" ] && [ "$(uname -s)" = Linux ] ||
    { echo "--built packages this machine's own build, not one for $arch" >&2; exit 2; }
  bin=target/release/remotesync-cli
  [ -x "$bin" ] || { echo "$bin not found: scripts/build-linux.sh builds it" >&2; exit 1; }
  deb_target=(--variant native)
elif command -v cross >/dev/null; then
  step "Building remotesync-cli for $arch"
  # Its own target dir: objects built against this machine's glibc mustn't
  # be reused.
  cross build --release --locked -p remotesync-cli --target "$triple" --target-dir target/cross
  bin="target/cross/$triple/release/remotesync-cli"
  deb_target=(--target "$triple")
  export CARGO_TARGET_DIR=target/cross   # where cargo-deb finds it
elif [ "$host" = "$arch" ] && [ "$(uname -s)" = Linux ]; then
  step "Building remotesync-cli for $arch"
  echo "(no cross: building natively; the binary needs this machine's glibc or newer)"
  cargo build --release --locked -p remotesync-cli
  bin=target/release/remotesync-cli
  deb_target=(--variant native)
else
  echo "cross not found: cargo install cross (and have Docker or Podman running)" >&2; exit 1
fi
glibc=$(objdump -T "$bin" 2>/dev/null | grep -o 'GLIBC_[0-9.]*' | sort -uV | tail -1 || true)
echo "needs ${glibc:-glibc ?}"

step "Man pages and completions"
# From the commands' definitions, by a binary that runs here, run as
# `remotesync` (it names its commands as it was run).
if [ "$host" = "$arch" ]; then
  docs_bin=$bin
else
  env -u CARGO_TARGET_DIR cargo build -q --release --locked -p remotesync-cli
  docs_bin=target/release/remotesync-cli
fi
rm -rf target/gen-cli target/gen-cli-bin
mkdir -p target/gen-cli-bin
cp "$docs_bin" target/gen-cli-bin/remotesync
target/gen-cli-bin/remotesync gen-docs target/gen-cli
target/gen-cli-bin/remotesync --version

step "Package"
mkdir -p dist
# Only this build's package for this architecture (and its checksum).
$keep_old || rm -f dist/remotesync-cli_*_"$debarch".deb dist/remotesync-cli_*_"$debarch".deb.sha256
# The package carries this build's own version (a test build's, like
# 0.1.2-dev.4+gabc1234), as `remotesync --version` reports it.
version=${REMOTESYNC_VERSION:-$(target/gen-cli-bin/remotesync --version | awk '{print $2}')}
# Already built (and stripped) above.
# As a Debian version: ~ before a pre-release or dev part, so it sorts first.
pkg=$(cargo deb -p remotesync-cli --no-build --no-strip --deb-version "${version/-/\~}" "${deb_target[@]}" --output dist/ | tail -1)
(cd dist && sha256sum "$(basename "$pkg")" > "$(basename "$pkg").sha256" && cat "$(basename "$pkg").sha256")
echo
echo "Done: $pkg"
