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
# The highest release tag behind HEAD, and the commits since it that changed
# RemoteSync's folder. In the monorepo, release tags are remotesync/<tag> on
# the commits `git subtree split` made for the public repository: such a tag
# stands for the newest monorepo commit whose remotesync/ folder holds
# exactly the tagged files.
folder=$(git rev-parse --show-prefix); folder=${folder%/}
path=":/$folder"
trees=""   # "<commit> <folder's tree>" for each commit that changed it, newest first
best="" best_key="" best_src=""
while IFS= read -r t; do
  [ -n "$t" ] || continue
  v=${t#remotesync/}; v=${v#"$prefix"}
  [[ $v =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)(-pre([0-9]+))?$ ]] || continue
  pre=${BASH_REMATCH[5]:-999999999}
  key=$(printf '%010d%010d%010d%010d' "${BASH_REMATCH[1]}" "${BASH_REMATCH[2]}" "${BASH_REMATCH[3]}" "$pre")
  [ -z "$best_key" ] || [[ $key > $best_key ]] || continue
  at=$(git rev-parse "$t^{commit}" 2>/dev/null) || continue
  src=""
  if git merge-base --is-ancestor "$at" HEAD 2>/dev/null; then
    src=$at
  elif [ -n "$folder" ]; then
    tree=$(git rev-parse "$t^{tree}" 2>/dev/null) || continue
    if [ -z "$trees" ]; then
      commits=$(git rev-list HEAD -- "$path")
      trees=$(paste -d' ' <(echo "$commits") <(sed "s|\$|:$folder|" <<<"$commits" | git cat-file --batch-check='%(objectname)'))
    fi
    src=$(awk -v t="$tree" '$2 == t { print $1; exit }' <<<"$trees")
  fi
  [ -n "$src" ] || continue
  best=$v best_key=$key best_src=$src
done < <(git tag -l "${prefix}[0-9]*" "remotesync/${prefix}[0-9]*")
if [ -n "$best" ]; then
  count=$(git rev-list --count "$best_src..HEAD" -- "$path")
  [[ $best =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)(-pre([0-9]+))?$ ]]
  maj=${BASH_REMATCH[1]} min=${BASH_REMATCH[2]} pat=${BASH_REMATCH[3]} pre=${BASH_REMATCH[5]}
  if [ "$count" = 0 ]; then
    version=$best; [ -n "$dirty" ] && version="$best+g$sha$dirty"
  elif [ -n "$pre" ]; then
    version="$maj.$min.$pat-pre$((pre + 1)).dev.$count+g$sha$dirty"
  else
    version="$maj.$min.$((pat + 1))-dev.$count+g$sha$dirty"
  fi
fi
if [ -z "$version" ]; then
  # No tag yet: before the first release, counting every commit.
  version="0.0.1-dev.$(git rev-list --count HEAD)+g$sha$dirty"
fi
printf 'export REMOTESYNC_VERSION=%q\nexport REMOTESYNC_COMMIT=%q\n' "$version" "$commit"
