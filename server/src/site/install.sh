#!/bin/sh
# Installs RemoteSync from the latest release, as this server links it:
#
#   curl -fsSL {{url}}/install | sh
#   wget -qO- {{url}}/install | sh
#
# macOS (Apple silicon): the app into /Applications. Linux (x86-64): the
# .deb with apt, or the .rpm with dnf or zypper. After that the app keeps
# itself up to date (Settings -> About). With pacman (Arch Linux and its
# derivatives): the .deb, repackaged for pacman with makepkg; run this script
# again to update.
#
# A Linux computer with no desktop: the command line only, running from
# boot as a systemd service for the user who ran this (no package, no GUI
# libraries). `sudo remotesync update` updates it; --uninstall removes it:
#
#   curl -fsSL {{url}}/install | sh -s -- --cli
#   curl -fsSL {{url}}/install | sh -s -- --cli --uninstall
set -eu

base="{{url}}"
host="{{host}}"

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }
as_root() { if [ "$(id -u)" = 0 ]; then "$@"; else sudo "$@"; fi; }

cli=false
uninstall=false
for arg in "$@"; do
  case "$arg" in
  --cli) cli=true ;;
  --uninstall) uninstall=true ;;
  *) die "unknown option: $arg (supported: --cli, and --uninstall with --cli)" ;;
  esac
done
if $uninstall && ! $cli; then
  die "--uninstall requires --cli: remove the app with the package manager"
fi

unit_path=/etc/systemd/system/remotesync@.service
bin_path=/usr/local/bin/remotesync
share=/usr/local/share
man_dir=$share/man/man1
bash_comp=$share/bash-completion/completions/remotesync
zsh_comp=$share/zsh/site-functions/_remotesync
fish_comp=$share/fish/vendor_completions.d/remotesync.fish
rss_path=/usr/local/bin/rss

# Man pages and shell completions, made by the installed binary itself.
install_docs() {
  as_root rm -f "$man_dir"/remotesync.1 "$man_dir"/remotesync-*.1 "$man_dir"/rss.1 "$man_dir"/rss-*.1
  "$bin_path" gen-docs "$tmp/docs" >/dev/null 2>&1 || return 0
  as_root mkdir -p "$man_dir" "$(dirname "$bash_comp")" "$(dirname "$zsh_comp")" "$(dirname "$fish_comp")"
  as_root install -m 644 "$tmp"/docs/man/*.1 "$man_dir"/
  as_root install -m 644 "$tmp/docs/completions/remotesync.bash" "$bash_comp"
  as_root install -m 644 "$tmp/docs/completions/_remotesync" "$zsh_comp"
  as_root install -m 644 "$tmp/docs/completions/remotesync.fish" "$fish_comp"
  if [ -f "$tmp/docs/completions/rss.bash" ]; then
    as_root install -m 644 "$tmp/docs/completions/rss.bash" "$(dirname "$bash_comp")/rss"
    as_root install -m 644 "$tmp/docs/completions/_rss" "$(dirname "$zsh_comp")/_rss"
    as_root install -m 644 "$tmp/docs/completions/rss.fish" "$(dirname "$fish_comp")/rss.fish"
  fi
}

# The user the service runs as: whoever ran this (through sudo, too).
cli_user() {
  user=${SUDO_USER:-$(id -un)}
  [ "$user" != root ] || die "run this script as the user RemoteSync is installed for (the script requests sudo when required)"
  printf '%s' "$user"
}

# Stops and disables every user's service.
disable_all() {
  for link in /etc/systemd/system/*.wants/remotesync@*.service; do
    [ -L "$link" ] || continue
    as_root systemctl disable --now "$(basename "$link")" || true
  done
}

cli_uninstall() {
  if [ -d /run/systemd/system ]; then disable_all; fi
  # Automatic updates (remotesync update --automatic on).
  if [ -f /etc/systemd/system/remotesync-update.timer ]; then
    as_root systemctl disable --now remotesync-update.timer || true
    as_root rm -f /etc/systemd/system/remotesync-update.timer /etc/systemd/system/remotesync-update.service
  fi
  as_root rm -f "$unit_path" "$bin_path" "$rss_path" "$bash_comp" "$zsh_comp" "$fish_comp" \
    "$(dirname "$bash_comp")/rss" "$(dirname "$zsh_comp")/_rss" "$(dirname "$fish_comp")/rss.fish" \
    "$man_dir"/remotesync.1 "$man_dir"/remotesync-*.1 "$man_dir"/rss.1 "$man_dir"/rss-*.1
  if [ -d /run/systemd/system ]; then as_root systemctl daemon-reload; fi
  say "Removed RemoteSync. The RemoteSync home (~/.config/remotesync) is kept."
}

cli_install() {
  [ -x /usr/bin/remotesync ] && die "RemoteSync is installed on this system from a package (the app, remotesync-cli or remotesync-host): update it with the package manager"
  case "$(uname -m)" in
  x86_64 | amd64) arch=x86_64 ;;
  aarch64 | arm64) arch=aarch64 ;;
  *) die "the RemoteSync command line is not available for $(uname -m)" ;;
  esac
  user=$(cli_user)
  fetch "cli-linux-$arch" "$tmp/remotesync"
  fetch "cli-linux-$arch.sha256" "$tmp/remotesync.sha256"
  want=$(cut -d' ' -f1 "$tmp/remotesync.sha256")
  if command -v sha256sum >/dev/null 2>&1; then
    got=$(sha256sum "$tmp/remotesync" | cut -d' ' -f1)
  else
    got=$(shasum -a 256 "$tmp/remotesync" | cut -d' ' -f1)
  fi
  case "$want" in
  *[!0-9a-f]* | "") die "no checksum for this download: see $base" ;;
  esac
  [ "$want" = "$got" ] || die "the download does not match its checksum"
  chmod 755 "$tmp/remotesync"
  as_root install -m 755 "$tmp/remotesync" "$bin_path"
  as_root ln -sf "$bin_path" "$rss_path"
  say "Installed $bin_path ($("$bin_path" --version)), and rss"
  install_docs

  if [ ! -d /run/systemd/system ]; then
    say "systemd is not available: run 'remotesync daemon' to keep RemoteSync running."
    return
  fi
  cat >"$tmp/unit" <<UNIT
# RemoteSync for one user, from boot (installed by install.sh --cli).
[Unit]
Description=RemoteSync for %i
Wants=network-online.target
After=network-online.target
StartLimitIntervalSec=0

[Service]
User=%i
ExecStart=$bin_path daemon
Restart=on-failure
RestartSec=5
NoNewPrivileges=yes

[Install]
WantedBy=multi-user.target
UNIT
  as_root install -m 644 "$tmp/unit" "$unit_path"
  as_root systemctl daemon-reload
  as_root systemctl enable "remotesync@$user"
  as_root systemctl restart "remotesync@$user"
  say "RemoteSync runs for $user from boot (systemctl status remotesync@$user)."
  say "Sign in with an enrollment key from one of your devices (Settings -> Account):"
  say "  remotesync login $base --key rsk_..."
}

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
  get "$base/download/$1" "$2" || die "could not download the file: see $base"
}

# With pacman: the .deb, repackaged with Arch's names for the libraries it
# requires (a PKGBUILD written here), built with makepkg as this user and
# installed with pacman, which then tracks it. The .deb's maintainer scripts
# become the package's install hooks.
pacman_install() {
  [ "$(id -u)" != 0 ] || die "on a system with pacman, run this script as a regular user (it requests sudo when required): makepkg does not build as root"
  command -v bsdtar >/dev/null 2>&1 || as_root pacman -S --needed --noconfirm libarchive
  command -v fakeroot >/dev/null 2>&1 || as_root pacman -S --needed --noconfirm fakeroot
  build="$tmp/build"
  mkdir "$build"
  fetch deb "$build/remotesync.deb"
  control_file() {
    bsdtar -xOf "$build/remotesync.deb" 'control.tar.*' | bsdtar -xOf - "./$1"
  }
  version=$(control_file control | sed -n 's/^Version: //p' | tr -- '-' '_')
  [ -n "$version" ] || die "the download is not a RemoteSync .deb"
  {
    printf 'post_install() {\nsh -s <<'"'"'REMOTESYNC_POSTINST'"'"'\n'
    control_file postinst
    printf 'REMOTESYNC_POSTINST\n}\n\npost_upgrade() {\n  post_install\n}\n\n'
    printf 'pre_remove() {\nsh -s -- remove <<'"'"'REMOTESYNC_PRERM'"'"'\n'
    control_file prerm
    printf 'REMOTESYNC_PRERM\n}\n'
  } > "$build/remotesync.install"
  cat > "$build/PKGBUILD" <<PKGBUILD
pkgname=remotesync
pkgver=$version
pkgrel=1
pkgdesc='File transfer, folder synchronization, chat and remote access between your devices'
arch=(x86_64)
url='$base'
license=(MIT)
depends=(webkit2gtk-4.1 gtk3 libayatana-appindicator gstreamer gst-plugins-base gst-plugins-base-libs gst-plugins-bad)
optdepends=('gst-plugins-good: more audio and video formats' 'gst-plugins-ugly: more audio and video formats' 'libpulse: sound in remote desktop sessions')
options=(!strip !debug)
install=remotesync.install
source=(remotesync.deb)
noextract=(remotesync.deb)
sha256sums=(SKIP)

package() {
  bsdtar -xOf remotesync.deb 'data.tar.*' | bsdtar -xf - -C "\$pkgdir"
  # Arch's zsh reads completions from site-functions.
  if [ -d "\$pkgdir/usr/share/zsh/vendor-completions" ]; then
    mkdir -p "\$pkgdir/usr/share/zsh/site-functions"
    mv "\$pkgdir"/usr/share/zsh/vendor-completions/* "\$pkgdir/usr/share/zsh/site-functions/"
    rmdir "\$pkgdir/usr/share/zsh/vendor-completions"
  fi
}
PKGBUILD
  (cd "$build" && makepkg --syncdeps --install --noconfirm) || die "the package was not built or installed (see above)"
}

if $cli; then
  [ "$(uname -s)" = Linux ] || die "--cli is supported only on Linux: on this system, install the app"
  if $uninstall; then cli_uninstall; else cli_install; fi
  exit 0
fi

case "$(uname -s)" in
Darwin)
  [ "$(uname -m)" = arm64 ] || die "RemoteSync for macOS requires an Apple silicon Mac"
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
  elif command -v pacman >/dev/null 2>&1; then
    pacman_install
  else
    die "apt, dnf, zypper or pacman is required: download a package from $base"
  fi
  say "Installed. Open RemoteSync from your applications menu."
  ;;
*)
  die "on Windows, download the installer from $base"
  ;;
esac
say "Then sign in with the server $host."
