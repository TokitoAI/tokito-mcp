#!/usr/bin/env bash
# Fetch every catalog source at its pin into <dir>/<source id>.
#
# crates/pack/sources.json is the only place the pins live. Each result is a
# bare repository holding just the pinned commit: the packer reads committed
# blobs, so no working tree is needed.
#
# Usage: scripts/fetch-sources.sh <dir>
set -euo pipefail

dir="${1:?usage: scripts/fetch-sources.sh <dir>}"
manifest="$(dirname "$0")/../crates/pack/sources.json"
rows="$(jq -er '.sources[] | [.id, .repository, .commit] | @tsv' "$manifest")"

while IFS=$'\t' read -r id repository commit; do
  if [[ ! "$commit" =~ ^[0-9a-f]{40}$ ]]; then
    echo "${id} must be pinned to a 40-hex commit, got: ${commit}" >&2
    exit 1
  fi
  echo "--- fetch ${id} @ ${commit}"
  checkout="${dir}/${id}"
  git init --quiet --bare "$checkout"
  git -C "$checkout" fetch --quiet --depth=1 --no-tags "$repository" "$commit"
  git -C "$checkout" update-ref HEAD "$commit"
done <<<"$rows"
