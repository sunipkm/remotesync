#!/usr/bin/env bash
# Builds the Linux client into dist/: the desktop app as a .deb and an .rpm, and the
# headless client (remotesync-cli) as a plain binary, with checksums.
#
#   scripts/build-linux.sh                # tests, then both
#   scripts/build-linux.sh --cli-only     # just remotesync-cli (no GUI toolkit needed)
#   scripts/build-linux.sh --skip-tests
#   scripts/build-linux.sh --deps         # first apt-get install the build dependencies
#   scripts/build-linux.sh --install      # then install the .deb or .rpm (sudo)
#   scripts/build-linux.sh --keep-old     # keep earlier builds' packages in dist/
#
# Needs Rust and, for the app, Node.js 20+ and WebKitGTK 4.1 (see --deps).
# Builds for this machine's architecture (x86_64 on the usual PC).
set -euo pipefail
cd "$(dirname "$0")/.."

cli_only=false; tests=true; deps=false; install=false; keep_old=false
for a in "$@"; do
  case "$a" in
    --cli-only) cli_only=true ;;
    --skip-tests) tests=false ;;
    --deps) deps=true ;;
    --install) install=true ;;
    --keep-old) keep_old=true ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    *) echo "unknown option $a" >&2; exit 2 ;;
  esac
done

step() { printf '\n==> %s\n' "$*"; }
arch=$(uname -m)

if $deps; then
  step "Installing build dependencies"
  sudo apt-get update
  sudo apt-get install -y build-essential pkg-config curl libssl-dev
  $cli_only || sudo apt-get install -y libwebkit2gtk-4.1-dev \
    libayatana-appindicator3-dev librsvg2-dev libxdo-dev \
    libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev
fi

command -v cargo >/dev/null || { echo "cargo not found: install Rust from https://rustup.rs" >&2; exit 1; }
if ! $cli_only; then
  command -v npm >/dev/null || { echo "npm not found: install Node.js 20+" >&2; exit 1; }
  pkg-config --exists webkit2gtk-4.1 ||
    { echo "WebKitGTK 4.1 not found: run with --deps (or --cli-only)" >&2; exit 1; }
fi

if ! $cli_only; then
  step "Frontend"
  npm ci --no-audit --no-fund
  # The app crate embeds the built frontend, so build it before any cargo step.
  npm run build
fi

if $tests; then
  step "Tests"
  if $cli_only; then
    cargo test --locked -p remotesync-net -p remotesync-coord -p remotesync-core -p remotesync-desktop -p remotesync-server
  else
    npm test
    cargo test --locked --workspace
  fi
fi

mkdir -p dist

step "Terminal client"
cargo build --release --locked -p remotesync-cli
cli="remotesync-cli-linux-$arch"
cp target/release/remotesync-cli "dist/$cli"
"./dist/$cli" --version

if ! $cli_only; then
  # One build, two packages: Debian/Ubuntu and Fedora/openSUSE. Each is
  # also its own update file (the updater installs the kind it came from).
  step "Desktop app (.deb and .rpm)"
  # The packages carry this build's own version (a test build's, like
  # 0.1.2-dev.4+gabc1234.dirty), as the app reports it, not the last
  # release's from tauri.conf.json.
  version=$("./dist/$cli" --version | awk '{print $2}')
  npx tauri build --bundles deb,rpm --config "{\"version\":\"$version\"}"
  deb=$(ls -t target/release/bundle/deb/*.deb | head -1)
  rpm=$(ls -t target/release/bundle/rpm/*.rpm | head -1)
  # Only this build's packages (and their checksums) in dist/.
  $keep_old || rm -f dist/RemoteSync_*.deb dist/RemoteSync_*.deb.sha256 \
    dist/RemoteSync-*.rpm dist/RemoteSync-*.rpm.sha256
  cp "$deb" "$rpm" dist/
fi

step "Checksums"
(
  cd dist
  for f in "$cli" $($cli_only || echo "$(basename "$deb") $(basename "$rpm")"); do
    sha256sum "$f" > "$f.sha256"
    cat "$f.sha256"
  done
)

if $install && ! $cli_only; then
  step "Installing"
  if command -v apt-get >/dev/null; then
    sudo apt-get install -y "./dist/$(basename "$deb")"
  elif command -v dnf >/dev/null; then
    sudo dnf install -y "./dist/$(basename "$rpm")"
  else
    sudo zypper --non-interactive install --allow-unsigned-rpm "./dist/$(basename "$rpm")"
  fi
fi
echo
echo "Done: $(cd dist && ls -1 | tr '\n' ' ')"
