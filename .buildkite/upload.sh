#!/usr/bin/env bash
# Bootstrap step: hand the real pipeline to Buildkite.
#
# A committed script rather than an inline `buildkite-agent pipeline upload`,
# because the self-hosted agents run with no-command-eval=true and refuse
# anything that is not a path in the checkout.
#
# Dispatch rules:
#   1. If TASK is set, this is a manual or scheduled run (Buildkite has no
#      workflow_dispatch). Validate TASK loudly and upload ONLY that task's
#      committed pipeline file — never CI or release.
#   2. Otherwise, upload .buildkite/pipeline.yml (CI), and if BUILDKITE_TAG
#      is set, also upload .buildkite/release.yml.
#
# The tag/no-tag decision lives here, in bash, and not as
# `if: build.tag != null` on steps inside a checked-in pipeline.yml, for
# the same reason tokito-api's upload.sh gives: that conditional's exact
# semantics were never verified, and on two real tag builds — tokito-api
# #101 on master, #103 on branch v0.10.24 at commit d87b1d1 — every gated
# step silently failed to appear. The build page showed only "3 skipped
# steps hidden": no error, no red step, nothing to click on. v0.10.24 never
# published to GHCR, and nobody found out from the build itself.
set -euo pipefail

if [ -n "${TASK:-}" ]; then
  case "${TASK}" in
    public-edge)
      echo "--- :satellite: TASK=public-edge — uploading public-edge pipeline"
      buildkite-agent pipeline upload .buildkite/public-edge.yml
      ;;
    *)
      echo "TASK='${TASK}' is not one of: public-edge" >&2
      exit 1
      ;;
  esac
  exit 0
fi

buildkite-agent pipeline upload .buildkite/pipeline.yml

if [ -n "${BUILDKITE_TAG:-}" ]; then
  echo "--- :label: BUILDKITE_TAG=${BUILDKITE_TAG} — uploading release pipeline"
  buildkite-agent pipeline upload .buildkite/release.yml

  # Best-effort. An annotation failing here is a cosmetic loss, not a reason
  # to fail a build that otherwise correctly uploaded the release pipeline.
  buildkite-agent annotate --style info --context "release-decision" <<EOF || true
**Tag build: \`${BUILDKITE_TAG}\`.** Release pipeline uploaded. Publication is
explicitly gated on required CI. The deploy host watches published releases.
EOF
else
  echo "--- :label: no tag on this build — CI only"

  buildkite-agent annotate --style info --context "release-decision" <<EOF || true
No tag on this build (\`BUILDKITE_TAG\` unset). CI only — no release pipeline
was uploaded, nothing will publish.
EOF
fi
