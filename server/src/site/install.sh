#!/bin/sh
# Installs RemoteSync from the latest release, as this server links it:
#
#   curl -fsSL {{url}}/install | sh
#   wget -qO- {{url}}/install | sh
#
# macOS (Apple silicon): the app into /Applications. Linux (x86-64): the
# .deb with apt, or the .rpm with dnf or zypper. After that the app keeps
# itself up to date (Settings -> Updates).
set -eu

base="{{url}}"
host="{{host}}"

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

tmp=$(mktemp -d)
cleanup() {
  if [ -d "$tmp/mnt" ]; then hdiutil detach -quiet "$tmp/mnt" 2>/dev/null || true; fi
  rm -rf "$tmp"
}
trap cleanup EXIT INT TERM

# curl or wget, whichever there is (many Linux systems have only one).
if command -v curl >/dev/null 2>&1; then
  get() { curl -fL --progress-bar -o "$2" "$1"; }
elif command -v wget >/dev/null 2>&1; then
  get() { wget -q -O "$2" "$1"; }
else
  die "neither curl nor wget is installed"
fi

fetch() {
  say "Downloading RemoteSync ($1)..."
  get "$base/download/$1" "$2" || die "couldn't download it: see $base"
}

case "$(uname -s)" in
Darwin)
  [ "$(uname -m)" = arm64 ] || die "RemoteSync for macOS needs an Apple silicon Mac"
  fetch macos "$tmp/RemoteSync.dmg"
  mkdir "$tmp/mnt"
  hdiutil attach -nobrowse -readonly -noverify -quiet -mountpoint "$tmp/mnt" "$tmp/RemoteSync.dmg"
  [ -d "$tmp/mnt/RemoteSync.app" ] || die "the download has no RemoteSync.app"
  # A running copy keeps going in the menu bar: stop it first.
  if pkill -x remotesync 2>/dev/null; then sleep 1; fi
  dest=/Applications/RemoteSync.app
  if [ -w /Applications ]; then
    rm -rf "$dest" && ditto "$tmp/mnt/RemoteSync.app" "$dest"
  else
    as_root rm -rf "$dest" && as_root ditto "$tmp/mnt/RemoteSync.app" "$dest"
  fi
  hdiutil detach -quiet "$tmp/mnt"
  rmdir "$tmp/mnt"
  say "Installed $dest"
  open "$dest"
  ;;
Linux)
  [ "$(uname -m)" = x86_64 ] || die "RemoteSync for Linux is built for x86-64 (this is $(uname -m))"
  # apt reads the package as its own user.
  chmod 755 "$tmp"
  if command -v apt-get >/dev/null 2>&1; then
    fetch deb "$tmp/remotesync.deb"
    chmod 644 "$tmp/remotesync.deb"
    as_root apt-get install -y "$tmp/remotesync.deb"
  elif command -v dnf >/dev/null 2>&1; then
    fetch rpm "$tmp/remotesync.rpm"
    as_root dnf install -y "$tmp/remotesync.rpm"
  elif command -v zypper >/dev/null 2>&1; then
    fetch rpm "$tmp/remotesync.rpm"
    as_root zypper --non-interactive install --allow-unsigned-rpm "$tmp/remotesync.rpm"
  else
    die "no apt, dnf or zypper here: download a package from $base"
  fi
  say "Installed. Open RemoteSync from your applications menu."
  ;;
*)
  die "on Windows, download the installer from $base"
  ;;
esac
say "Then sign in with the server $host."
