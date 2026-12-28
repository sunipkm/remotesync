#!/usr/bin/env bash
# Packages the library crates as for crates.io, without publishing: they
# build from their own files only, which is found out here, not when half of
# them are published. Run by CI and by the apps' release.
#
#   scripts/package-crates.sh
set -euo pipefail
cd "$(dirname "$0")/.."
# The forks from this repository: their new versions are published with the
# release, after this.
forks=(noq-proto noq iroh-relay iroh user-notify)
patches=()
for fork in "${forks[@]}"; do
  patches+=(--config "patch.crates-io.remotesync-$fork.path=\"$PWD/$fork\"")
done
for fork in "${forks[@]}"; do
  cargo package --no-verify --allow-dirty --manifest-path "$fork/Cargo.toml" --target-dir target "${patches[@]}"
done
cargo package --no-verify "${patches[@]}" -p remotesync-net -p remotesync-coord \
  -p remotesync-input -p remotesync-stream -p remotesync-core -p remotesync-desktop
