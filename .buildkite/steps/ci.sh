#!/usr/bin/env bash
# fmt, clippy, tests, version agreement and cargo-deny, inside the pinned image,
# then the production compose check and the Docker health + MCP smoke on the
# host, one after another in this one Buildkite job. Buildkite runs only a few
# jobs at once across the whole org, and each job waits for a slot and pays for
# its own checkout, so the host checks ride this step instead of taking their
# own (tokito-infra#126).
#
# A failing check does not stop the others: the summary at the end names each
# check that failed, and the step fails if any did.
set -uo pipefail

# run-in-image.sh mounts the working directory as the checkout.
cd "$(dirname "$0")/../.." || exit 1

checks=(
  ":rust: just ci|.buildkite/steps/run-in-image.sh ci"
  ":whale: production compose|.buildkite/steps/validate-compose.sh"
  ":whale: docker health + MCP smoke|.buildkite/steps/docker-smoke.sh"
)

failed=()
for check in "${checks[@]}"; do
  label="${check%%|*}"
  read -r -a cmd <<<"${check#*|}"
  echo "--- ${label}"
  if "${cmd[@]}"; then
    echo "passed: ${label}"
  else
    rc=$?
    echo "^^^ +++"
    echo "FAILED (exit ${rc}): ${label}"
    failed+=("${label} (exit ${rc})")
  fi
done

echo "+++ ci step: $(( ${#checks[@]} - ${#failed[@]} )) of ${#checks[@]} checks passed"
if [ "${#failed[@]}" -gt 0 ]; then
  for f in "${failed[@]}"; do echo "FAILED: ${f}"; done
  exit 1
fi
echo "all passed"
