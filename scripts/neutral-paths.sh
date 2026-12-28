# Sourced by the build scripts before a release build: the programs name
# their source files (in panic messages) by neutral paths, not by the folders
# and the user name of the computer that built them.
#
#   . scripts/neutral-paths.sh
#
# Encoded, not RUSTFLAGS: a path may contain a space. Sourced again by a
# script that another one runs, it changes nothing: other flags would build
# everything again. Keep in step with neutral-paths.ps1.
neutral_paths() {
  local sep=$'\x1f' flags=${CARGO_ENCODED_RUSTFLAGS:-} rustup=${RUSTUP_HOME:-$HOME/.rustup}
  case "$flags" in *"=/remotesync"*) return ;; esac
  [ -n "$flags" ] || flags=${RUSTFLAGS:-}
  [ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ] || flags=${flags// /$sep}
  # The last one that matches is used: from the widest folder to the narrowest.
  local map
  for map in "$HOME=/home" "$PWD=/remotesync" "$rustup=/rustup" "${CARGO_HOME:-$HOME/.cargo}=/cargo"; do
    flags="$flags${flags:+$sep}--remap-path-prefix=$map"
  done
  export CARGO_ENCODED_RUSTFLAGS="$flags"
}
neutral_paths
