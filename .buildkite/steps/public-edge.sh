#!/usr/bin/env bash
# Credential-free production MCP protocol smoke against mcp.tokito.dev.
#
# Ported from the retired `.github/workflows/public-edge.yml`. Resolves the
# latest immutable release version, then runs scripts/protocol-smoke.sh.
set -euo pipefail

cd "$(dirname "$0")/../.."

REPO="TokitoAI/tokito-mcp"

if [ -x /usr/local/bin/tokito-gh-token ]; then
  GH_TOKEN="$(/usr/local/bin/tokito-gh-token)"
  export GH_TOKEN
fi

echo "--- resolve latest immutable release version"
tag="$(gh release view --repo "$REPO" --json tagName --jq .tagName)"
if [[ ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "latest release tag is not vMAJOR.MINOR.PATCH: ${tag}" >&2
  exit 1
fi

export TOKITO_MCP_EXPECTED_VERSION="${tag#v}"
export TOKITO_MCP_USER_AGENT="${TOKITO_MCP_USER_AGENT:-tokito/production-edge-smoke}"

echo "--- exercise public REST and stateful MCP boundary (expect ${TOKITO_MCP_EXPECTED_VERSION})"
bash scripts/protocol-smoke.sh https://mcp.tokito.dev/mcp
