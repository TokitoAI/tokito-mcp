#!/usr/bin/env bash
# Pack the catalog, build the server binary and GHCR image, smoke the image,
# push it, and cut the GitHub Release.
#
# Ported from the retired `.github/workflows/release.yml`. Runs on the host:
# it drives docker, git clones of the KiCad libraries, and `gh`.
#
# Two credentials, same split as tokito-api's release-publish.sh:
#   * GHCR push uses a classic PAT from tokito-ghcr-token (App tokens cannot
#     push to GHCR).
#   * Creating the release uses a one-hour GitHub App installation token from
#     tokito-gh-token. The token is minted again immediately before the `gh`
#     release calls: this step can run for ~90 minutes and the token lasts 1h.
# Secrets never appear in argv or logs.
#
# Image provenance and SBOM are BuildKit attestations (`--provenance --sbom`)
# and need no GitHub OIDC. GitHub Actions Sigstore attestations are still not
# produced here: Linux agents have no GitHub OIDC issuer. SHA256SUMS on the
# release is a self-consistency check of the downloaded files, not proof that
# the release was untampered.
#
# A retry must not rebuild. If `${REPO_IMAGE}:${version}` already exists, this
# script reuses that digest and the release's existing symbols.sqlite, or
# refuses rather than pushing a new digest over the published tag.
set -euo pipefail

cd "$(dirname "$0")/../.."

: "${BUILDKITE_TAG:?this step only runs on a tag build}"
: "${CI_IMAGE:?release.yml must set CI_IMAGE}"

version="$BUILDKITE_TAG"
REPO_GH="TokitoAI/tokito-mcp"
REPO_IMAGE="ghcr.io/tokitoai/tokito-mcp"

# The retired workflow triggered on `v*.*.*`, which also matched `v1.2.3-rc1`.
# This pipeline publishes only vMAJOR.MINOR.PATCH; `-rcN` tags are rejected.
if [[ ! "$version" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "refusing to publish a tag that is not vMAJOR.MINOR.PATCH: $version" >&2
  exit 1
fi

# Default pins match the retired workflow. Override with env for a one-off
# rebuild (the old workflow_dispatch kicad_symbols_ref input).
KICAD_SYMBOLS_REF="${KICAD_SYMBOLS_REF:-90c39c3880f0062a56b5944d428edc846968d72b}"
KICAD_FOOTPRINTS_REF="${KICAD_FOOTPRINTS_REF:-2b941bf1d97862be429793b46fd52a5add09a2fc}"

require_40_hex() {
  local name="$1" value="$2"
  if [[ ! "$value" =~ ^[0-9a-f]{40}$ ]]; then
    echo "${name} must be a 40-hex commit, got: ${value}" >&2
    exit 1
  fi
}
require_40_hex KICAD_SYMBOLS_REF "$KICAD_SYMBOLS_REF"
require_40_hex KICAD_FOOTPRINTS_REF "$KICAD_FOOTPRINTS_REF"

mint_gh_token() {
  GH_TOKEN="$(/usr/local/bin/tokito-gh-token)"
  export GH_TOKEN
}

BUILDX_BUILDER=""
cleanup() {
  docker logout ghcr.io >/dev/null 2>&1 || true
  if [ -n "$BUILDX_BUILDER" ]; then
    docker buildx rm "$BUILDX_BUILDER" >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

echo "--- login to ghcr.io"
GHCR_TOKEN="$(/usr/local/bin/tokito-ghcr-token)"
printf '%s' "$GHCR_TOKEN" | docker login ghcr.io -u x-access-token --password-stdin
unset GHCR_TOKEN

reuse_published=0
inspect_err=""
if inspect_err="$(docker manifest inspect "${REPO_IMAGE}:${version}" 2>&1 >/dev/null)"; then
  echo "--- ${REPO_IMAGE}:${version} already exists; skipping rebuild and push"
  mint_gh_token
  mkdir -p ci-out
  if gh release download "$version" --repo "$REPO_GH" --dir ci-out --clobber \
    --pattern symbols.sqlite \
    --pattern manifest.json \
    --pattern build.log \
    --pattern tokito-mcp-server-linux-x86_64 \
    --pattern SHA256SUMS; then
    reuse_published=1
    symbols_blake3="$(jq -r '.artifacts[] | select(.name=="symbols.sqlite") | .blake3' ci-out/manifest.json)"
    if [[ ! "$symbols_blake3" =~ ^[0-9a-f]{64}$ ]]; then
      echo "existing release manifest.json did not contain a symbols.sqlite blake3" >&2
      exit 1
    fi
  else
    echo "refusing to rebuild ${REPO_IMAGE}:${version}: the image is already published, and the GitHub Release has no reusable symbols.sqlite. A rebuild would push a new digest that can disagree with any later catalog." >&2
    exit 1
  fi
elif ! grep -qiE 'manifest unknown|no such manifest|not found' <<<"$inspect_err"; then
  echo "could not inspect ${REPO_IMAGE}:${version}: ${inspect_err}" >&2
  exit 1
fi

if [ "$reuse_published" != 1 ]; then
  echo "--- verify package and release versions"
  # cargo metadata needs the toolchain in the CI image; the agent host may not
  # have cargo on PATH.
  docker run --rm --user 0:0 \
    --volume "$PWD:/work" \
    --workdir /work \
    "$CI_IMAGE" \
    python3 scripts/check-version.py --release-tag "$version"

  mkdir -p ci-out
  rm -rf ci-out/kicad-symbols ci-out/kicad-footprints.git
  rm -f ci-out/symbols.sqlite ci-out/manifest.json ci-out/build.log \
    ci-out/tokito-mcp-pack ci-out/tokito-mcp-server \
    ci-out/tokito-mcp-server-linux-x86_64 ci-out/SHA256SUMS

  echo "--- build packer and server in ${CI_IMAGE}"
  # Separate cargo invocations match the retired workflow's two jobs and avoid
  # feature unification from building both packages together.
  docker run --rm --user 0:0 \
    --volume "$PWD:/work" \
    --workdir /work \
    --volume "tokito-cargo-registry:/usr/local/cargo/registry" \
    --volume "tokito-cargo-git:/usr/local/cargo/git" \
    --volume "tokito-target-${BUILDKITE_PIPELINE_SLUG:-local}:/work/target" \
    --env CARGO_TERM_COLOR=always \
    "$CI_IMAGE" \
    bash -euo pipefail -c '
      git config --system --add safe.directory /work
      # The target volume is shared with CI builds of other branches. Hold it and
      # rebuild our own crates, so only code from this tag can be in the binaries.
      exec 9>/work/target/.tokito-ci.lock
      flock 9
      cargo clean --release --locked -p tokito-symbols -p tokito-mcp-pack -p tokito-mcp-server
      cargo build --release --locked -p tokito-mcp-pack
      cargo build --release --locked -p tokito-mcp-server
      mkdir -p /work/ci-out
      chmod 1777 /work/ci-out
      cp target/release/tokito-mcp-pack /work/ci-out/tokito-mcp-pack
      cp target/release/tokito-mcp-server /work/ci-out/tokito-mcp-server
    '

  echo "--- clone kicad-symbols @ ${KICAD_SYMBOLS_REF}"
  git clone --filter=blob:none https://gitlab.com/kicad/libraries/kicad-symbols.git ci-out/kicad-symbols
  git -C ci-out/kicad-symbols checkout "$KICAD_SYMBOLS_REF"
  echo "Checked out kicad-symbols @ $(git -C ci-out/kicad-symbols rev-parse HEAD)"

  echo "--- fetch pinned KiCad footprint objects @ ${KICAD_FOOTPRINTS_REF}"
  git init --bare ci-out/kicad-footprints.git
  git -C ci-out/kicad-footprints.git fetch --depth=1 --no-tags \
    https://gitlab.com/kicad/libraries/kicad-footprints.git "$KICAD_FOOTPRINTS_REF"
  git -C ci-out/kicad-footprints.git update-ref HEAD "$KICAD_FOOTPRINTS_REF"

  echo "--- run packer"
  docker run --rm --user 0:0 \
    --volume "$PWD:/work" \
    --workdir /work \
    "$CI_IMAGE" \
    bash -euo pipefail -c '
      git config --system --add safe.directory /work
      ./ci-out/tokito-mcp-pack \
        --src ci-out/kicad-symbols \
        --out ci-out/symbols.sqlite \
        --source-commit "'"${KICAD_SYMBOLS_REF}"'" \
        --footprints-src ci-out/kicad-footprints.git \
        --footprints-commit "'"${KICAD_FOOTPRINTS_REF}"'"
    '

  symbols_blake3="$(jq -r '.artifacts[] | select(.name=="symbols.sqlite") | .blake3' ci-out/manifest.json)"
  if [[ ! "$symbols_blake3" =~ ^[0-9a-f]{64}$ ]]; then
    echo "manifest.json did not contain a symbols.sqlite blake3" >&2
    exit 1
  fi
  echo "symbols_blake3=${symbols_blake3}"
  echo "--- build.log"
  cat ci-out/build.log

  echo "--- stage catalog for docker build context"
  cp ci-out/symbols.sqlite ./symbols.sqlite

  if ! docker buildx version >/dev/null 2>&1; then
    echo "docker buildx is required to publish provenance and SBOM attestations" >&2
    exit 1
  fi

  # The default docker driver cannot attach SBOM/provenance. A docker-container
  # builder can, and needs no GitHub OIDC.
  BUILDX_BUILDER="tokito-mcp-release-${BUILDKITE_BUILD_NUMBER:-local}-${BUILDKITE_RETRY_COUNT:-0}"
  docker buildx rm "$BUILDX_BUILDER" >/dev/null 2>&1 || true
  docker buildx create --name "$BUILDX_BUILDER" --driver docker-container --use >/dev/null

  echo "--- build ${REPO_IMAGE}:${version} for smoke"
  docker buildx build \
    --builder "$BUILDX_BUILDER" \
    --load \
    --build-arg "SYMBOLS_BLAKE3=${symbols_blake3}" \
    --label "org.opencontainers.image.source=https://github.com/${REPO_GH}" \
    --label "org.opencontainers.image.revision=${BUILDKITE_COMMIT:-}" \
    --label "org.opencontainers.image.version=${version}" \
    --tag "tokito-mcp:release" \
    .

  echo "--- smoke the release image before push"
  # Reuse the CI smoke against the image we just built: skip the catalog
  # download by pointing the smoke at this image tag via TOKITO_MCP_SMOKE_IMAGE.
  TOKITO_MCP_SMOKE_IMAGE="tokito-mcp:release" \
    TOKITO_MCP_SMOKE_SKIP_DOWNLOAD=1 \
    TOKITO_MCP_EXPECTED_VERSION="${version#v}" \
    .buildkite/steps/docker-smoke.sh

  echo "--- push with provenance and SBOM"
  docker buildx build \
    --builder "$BUILDX_BUILDER" \
    --provenance=true \
    --sbom=true \
    --push \
    --build-arg "SYMBOLS_BLAKE3=${symbols_blake3}" \
    --label "org.opencontainers.image.source=https://github.com/${REPO_GH}" \
    --label "org.opencontainers.image.revision=${BUILDKITE_COMMIT:-}" \
    --label "org.opencontainers.image.version=${version}" \
    --tag "${REPO_IMAGE}:${version}" \
    --tag "${REPO_IMAGE}:latest" \
    .

  echo "--- stage release files"
  strip ci-out/tokito-mcp-server
  cp ci-out/tokito-mcp-server ci-out/tokito-mcp-server-linux-x86_64
  (
    cd ci-out
    sha256sum symbols.sqlite manifest.json build.log tokito-mcp-server-linux-x86_64 > SHA256SUMS
  )
fi

release_notes="$(cat <<EOF
## tokito-mcp ${version}

### Artifacts
- \`symbols.sqlite\` — the catalog: symbol bodies + FTS index (~26 MB)
- \`manifest.json\` — versions, counts, blake3 checksums
- \`build.log\`     — top libs, dangling extends, sizes
- \`tokito-mcp-server-linux-x86_64\` — pre-built server binary
- \`SHA256SUMS\` — SHA-256 of the files above

### Docker
\`\`\`
docker pull ghcr.io/tokitoai/tokito-mcp:${version}
\`\`\`

Publishing this image does not deploy production. Follow
[\`docs/deployment.md\`](https://github.com/${REPO_GH}/blob/${version}/docs/deployment.md)
and complete the external MCP protocol smoke test before declaring
\`https://mcp.tokito.dev/mcp\` updated.

### symbols.sqlite blake3
\`${symbols_blake3}\`
EOF
)"

echo "--- create the GitHub Release"
# Re-mint: the App token from earlier in a long step may already have expired.
mint_gh_token
if gh release view "$version" --repo "$REPO_GH" >/dev/null 2>&1; then
  echo "release $version already exists, uploading assets"
else
  gh release create "$version" \
    --repo "$REPO_GH" \
    --title "$version" \
    --generate-notes \
    --notes "$release_notes" \
    --verify-tag \
    --draft
fi

gh release upload "$version" \
  ci-out/symbols.sqlite \
  ci-out/manifest.json \
  ci-out/build.log \
  ci-out/tokito-mcp-server-linux-x86_64 \
  ci-out/SHA256SUMS \
  --repo "$REPO_GH" \
  --clobber

gh release edit "$version" --repo "$REPO_GH" --draft=false

echo "--- ${version} published"
