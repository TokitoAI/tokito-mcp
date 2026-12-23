#!/usr/bin/env bash
# Download the catalog of the newest published release other than <tag>, and
# print that release's tag. Prints nothing when there is no such release. A
# release without a catalog, such as v0.2.4, is passed over.
#
# Usage: scripts/previous-catalog.sh <tag> <file>
set -euo pipefail

tag="${1:?usage: scripts/previous-catalog.sh <tag> <file>}"
file="${2:?usage: scripts/previous-catalog.sh <tag> <file>}"
repo="TokitoAI/tokito-mcp"

tags="$(gh api --paginate "repos/${repo}/releases?per_page=100" \
  --jq '.[] | select((.draft or .prerelease) | not)
    | select(any(.assets[]; .name == "symbols.sqlite")) | .tag_name')"
previous="$(
  while read -r other; do
    if [[ "$other" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ && "$other" != "$tag" ]]; then
      echo "$other"
    fi
  done <<<"$tags" | sort -V | tail -n1
)"
if [ -n "$previous" ]; then
  gh release download "$previous" --repo "$repo" --clobber --pattern symbols.sqlite --output "$file"
  echo "$previous"
fi
