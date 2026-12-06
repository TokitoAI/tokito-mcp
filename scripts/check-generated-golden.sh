#!/usr/bin/env bash
# Check that tokito-mcp's copy of the generated-chain golden is byte-identical
# to tokito-api's (tokito#1370). The two halves of the chain test meet at this
# file: tokito-api records its read routes' JSON into it, and tokito-mcp's
# stub API serves it (crates/server/tests/generated.rs).
#
# Usage: scripts/check-generated-golden.sh <path-to-tokito-api-checkout>
# Check out tokito-api at the revision this repo is meant to match first.
set -euo pipefail

if [ "$#" -ne 1 ]; then
  echo "usage: $0 <path-to-tokito-api-checkout>" >&2
  exit 2
fi

root="$(cd "$(dirname "$0")/.." && pwd)"
ours="$root/crates/server/tests/fixtures/generated-chain.golden.json"
theirs="$1/crates/catalog-ingestion/tests/golden/generated-chain.golden.json"

for file in "$ours" "$theirs"; do
  if [ ! -f "$file" ]; then
    echo "missing golden file: $file" >&2
    exit 1
  fi
done

if ! diff -u "$theirs" "$ours"; then
  echo "generated-chain golden differs from tokito-api's; copy it byte for byte:" >&2
  echo "  cp '$theirs' '$ours'" >&2
  exit 1
fi
echo "generated-chain golden matches tokito-api"
