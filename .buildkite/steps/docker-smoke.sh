#!/usr/bin/env bash
# Build the runtime image from the latest released catalog, assert that catalog
# validation rejects a wrong BLAKE3, then health-check a container and run
# scripts/protocol-smoke.sh against it.
#
# Ported from the `Docker health + MCP smoke` job of the retired
# `.github/workflows/ci.yml`. Runs on the host: it drives `docker build` and
# `docker run`, and the CI image has no Docker client in it.
#
# Release publish sets TOKITO_MCP_SMOKE_SKIP_DOWNLOAD=1 and
# TOKITO_MCP_SMOKE_IMAGE to smoke an image it already built from the packed
# catalog, without downloading the previous release.
set -euo pipefail

cd "$(dirname "$0")/../.."

REPO="TokitoAI/tokito-mcp"
image="${TOKITO_MCP_SMOKE_IMAGE:-tokito-mcp:ci-${BUILDKITE_BUILD_NUMBER:-local}-${BUILDKITE_RETRY_COUNT:-0}}"
container="tokito-mcp-ci-${BUILDKITE_BUILD_NUMBER:-local}-${BUILDKITE_RETRY_COUNT:-0}-$$"
wrong_blake3="$(printf '0%.0s' {1..64})"
skip_download="${TOKITO_MCP_SMOKE_SKIP_DOWNLOAD:-0}"
# Only the CI tag this script builds is ours to delete. Release publish passes
# TOKITO_MCP_SMOKE_IMAGE=tokito-mcp:release and still needs that image after.
remove_ci_image=0
if [ -z "${TOKITO_MCP_SMOKE_IMAGE:-}" ]; then
  remove_ci_image=1
fi

# Short-lived GitHub App token on the agent; local runs can use an existing
# `gh` login. The token never appears in argv.
if [ -x /usr/local/bin/tokito-gh-token ]; then
  GH_TOKEN="$(/usr/local/bin/tokito-gh-token)"
  export GH_TOKEN
fi

cleanup() {
  local rc=$?
  if docker inspect "$container" >/dev/null 2>&1; then
    if [ "$rc" -ne 0 ]; then
      docker logs "$container" || true
    fi
    docker rm --force "$container" >/dev/null 2>&1 || true
  fi
  if [ "$remove_ci_image" = 1 ]; then
    docker rmi "$image" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

blake3_file() {
  local path="$1"
  if command -v b3sum >/dev/null 2>&1; then
    b3sum "$path" | awk '{print $1}'
    return
  fi
  # Agent has no b3sum: take the digest the packer wrote into the manifest.
  # The catalog-validator stage still checks the file against it.
  jq -r '.artifacts[] | select(.name=="symbols.sqlite") | .blake3' manifest.json
}

if [ "$skip_download" != 1 ]; then
  echo "--- download the latest released catalog"
  rm -f symbols.sqlite manifest.json
  gh release download --repo "$REPO" --pattern symbols.sqlite --pattern manifest.json
elif [ ! -f symbols.sqlite ]; then
  echo "TOKITO_MCP_SMOKE_SKIP_DOWNLOAD=1 but symbols.sqlite is missing" >&2
  exit 1
fi

if [ ! -f manifest.json ] && [ -f ci-out/manifest.json ]; then
  cp ci-out/manifest.json manifest.json
fi

catalog_blake3="$(blake3_file symbols.sqlite)"
if [[ ! "$catalog_blake3" =~ ^[0-9a-f]{64}$ ]]; then
  echo "could not resolve a 64-hex BLAKE3 for symbols.sqlite: ${catalog_blake3}" >&2
  exit 1
fi
if command -v b3sum >/dev/null 2>&1 && [ -f manifest.json ]; then
  manifest_blake3="$(jq -r '.artifacts[] | select(.name=="symbols.sqlite") | .blake3' manifest.json)"
  if [ "$catalog_blake3" != "$manifest_blake3" ]; then
    echo "symbols.sqlite BLAKE3 ${catalog_blake3} != manifest ${manifest_blake3}" >&2
    exit 1
  fi
fi

if [ -z "${TOKITO_MCP_SMOKE_IMAGE:-}" ]; then
  echo "--- build runtime image"
  docker build \
    --build-arg "SYMBOLS_BLAKE3=${catalog_blake3}" \
    --tag "$image" .
fi

echo "--- catalog validation must reject a wrong BLAKE3"
if docker build \
  --target catalog-validator \
  --build-arg "SYMBOLS_BLAKE3=${wrong_blake3}" \
  .; then
  echo "catalog validation accepted an incorrect BLAKE3" >&2
  exit 1
fi

echo "--- validate image health and protocol"
if [ -z "${TOKITO_MCP_EXPECTED_VERSION:-}" ]; then
  TOKITO_MCP_EXPECTED_VERSION="$(
    python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml", "rb"))["workspace"]["package"]["version"])'
  )"
  export TOKITO_MCP_EXPECTED_VERSION
fi

docker run --detach \
  --name "$container" \
  --publish 127.0.0.1::8090 \
  --health-interval 2s \
  --health-start-period 1s \
  --env TOKITO_MCP_ALLOWED_HOSTS=localhost,localhost:8090,127.0.0.1,127.0.0.1:8090 \
  "$image" >/dev/null

port="$(docker port "$container" 8090/tcp | head -n1 | sed 's/.*://')"
if [ -z "$port" ]; then
  echo "could not resolve published port for ${container}" >&2
  exit 1
fi

for _ in $(seq 1 30); do
  status="$(docker inspect --format '{{.State.Health.Status}}' "$container")"
  [[ "$status" == "healthy" ]] && break
  [[ "$status" == "unhealthy" ]] && exit 1
  sleep 2
done
[[ "$(docker inspect --format '{{.State.Health.Status}}' "$container")" == "healthy" ]]

echo "--- the image carries the licence notices"
for file in NOTICE.md licenses/*; do
  docker exec "$container" cat "/opt/tokito/$file" | cmp - "$file"
done

bash scripts/protocol-smoke.sh "http://127.0.0.1:${port}/mcp"
echo "docker smoke passed"
