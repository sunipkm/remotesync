#!/usr/bin/env bash
# Prints the build's version and commit, by the rules in
# build-support/commit.rs (keep the two in step), for builds whose own build
# script can't run git (the server inside cross's container):
#
#   eval "$(scripts/build-version.sh server-v)"
#   # sets REMOTESYNC_VERSION and REMOTESYNC_COMMIT
#
# The argument is the tag prefix: v (apps) or server-v (server).
set -euo pipefail
prefix=${1:?tag prefix: v or server-v}
cd "$(dirname "$0")/.."
sha=$(git rev-parse --short=7 HEAD)
dirty=""
# Only RemoteSync's own files (in the monorepo, the rest is another project).
[ -n "$(git --no-optional-locks status --porcelain --untracked-files=no -- .)" ] && dirty=".dirty"
commit=$sha; [ -n "$dirty" ] && commit="$sha-dirty"

version=""
# In the monorepo, release tags carry the project's folder: remotesync/v0.2.0.
if described=$(git describe --tags --long --match "${prefix}[0-9]*" --match "remotesync/${prefix}[0-9]*" HEAD 2>/dev/null); then
  count=${described%-g*}; count=${count##*-}
  tag=${described%-*-g*}; tag=${tag#remotesync/}; tag=${tag#"$prefix"}
  if [[ $tag =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)(-pre([0-9]+))?$ ]]; then
    maj=${BASH_REMATCH[1]} min=${BASH_REMATCH[2]} pat=${BASH_REMATCH[3]} pre=${BASH_REMATCH[5]}
    if [ "$count" = 0 ]; then
      version=$tag; [ -n "$dirty" ] && version="$tag+g$sha$dirty"
    elif [ -n "$pre" ]; then
      version="$maj.$min.$pat-pre$((pre + 1)).dev.$count+g$sha$dirty"
    else
      version="$maj.$min.$((pat + 1))-dev.$count+g$sha$dirty"
    fi
  fi
fi
if [ -z "$version" ]; then
  # No tag yet: before the first release, counting every commit.
  version="0.0.1-dev.$(git rev-list --count HEAD)+g$sha$dirty"
fi
printf 'export REMOTESYNC_VERSION=%q\nexport REMOTESYNC_COMMIT=%q\n' "$version" "$commit"
