#!/usr/bin/env bash
# Checks that a release tag is signed by the release key (GPG), before CI
# builds anything users will run. The key comes from the "release"
# environment's variables, not from the repository, so a commit can't swap
# it.
#
#   RELEASE_GPG_KEY=<armored public key> RELEASE_GPG_FINGERPRINT=<primary key fingerprint> \
#     scripts/verify-tag.sh <tag>
set -euo pipefail
tag=$1
: "${RELEASE_GPG_KEY:?set the release environment variable RELEASE_GPG_KEY (gpg --armor --export <key>)}"
: "${RELEASE_GPG_FINGERPRINT:?set the release environment variable RELEASE_GPG_FINGERPRINT}"
want=$(printf '%s' "$RELEASE_GPG_FINGERPRINT" | tr -d ' ' | tr '[:lower:]' '[:upper:]')

[ "$(git cat-file -t "refs/tags/$tag")" = tag ] ||
  { echo "error: $tag isn't an annotated (signed) tag" >&2; exit 1; }

# A keyring holding only the release key.
GNUPGHOME=$(mktemp -d); export GNUPGHOME
trap 'rm -rf "$GNUPGHOME"' EXIT
printf '%s\n' "$RELEASE_GPG_KEY" | gpg --quiet --batch --import 2>/dev/null

out=$(git verify-tag --raw "$tag" 2>&1) || { echo "$out" >&2; echo "error: $tag's signature doesn't verify" >&2; exit 1; }
# VALIDSIG ends with the primary key's fingerprint (also when a subkey signed).
echo "$out" | grep -q "^\[GNUPG:\] VALIDSIG .* $want\$" ||
  { echo "$out" >&2; echo "error: $tag isn't signed by $want" >&2; exit 1; }
echo "$tag: signed by $want"
