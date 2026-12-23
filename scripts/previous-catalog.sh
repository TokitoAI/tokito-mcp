#!/usr/bin/env bash
# Download the catalog of the newest published release other than <tag>, and
# print that release's tag. Prints nothing when there is no such release. Fails
# when that release has no catalog: an older one would miss the ids it added.
#
# Usage: scripts/previous-catalog.sh <tag> <file>
set -euo pipefail

tag="${1:?usage: scripts/previous-catalog.sh <tag> <file>}"
file="${2:?usage: scripts/previous-catalog.sh <tag> <file>}"
repo="TokitoAI/tokito-mcp"

tags="$(gh api --paginate "repos/${repo}/releases?per_page=100" \
  --jq '.[] | select((.draft or .prerelease) | not) | .tag_name')"
previous="$(
  while read -r other; do
    if [[ "$other" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ && "$other" != "$tag" ]]; then
      echo "$other"
    fi
  done <<<"$tags" | sort -V | tail -n1
)"
if [ -n "$previous" ]; then
  if ! gh release download "$previous" --repo "$repo" --clobber --pattern symbols.sqlite --output "$file"; then
    echo "could not download symbols.sqlite of release ${previous}, the newest other than ${tag}" >&2
    exit 1
  fi
  echo "$previous"
fi
