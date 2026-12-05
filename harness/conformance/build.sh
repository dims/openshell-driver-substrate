#!/usr/bin/env bash
# Build the image OpenShell's conformance tests run their sandboxes from, and
# write its digest to out/conformance.env.
#
#   REGISTRY=localhost:5001 harness/conformance/build.sh
set -o errexit -o nounset -o pipefail
shopt -s inherit_errexit
REGISTRY=${REGISTRY:?e.g. localhost:5001}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "${HERE}/../.." && pwd)
OUT=${REPO}/out
for t in docker go; do command -v "$t" >/dev/null || { echo "$t is not on PATH" >&2; exit 1; }; done
mkdir -p "${OUT}"
# shellcheck source=harness/scripts/crane.sh
. "${REPO}/harness/scripts/crane.sh"

docker build -q --provenance=false --sbom=false \
  -t "${REGISTRY}/openshell-conformance-workload:dev" "${HERE}" >/dev/null
docker push -q "${REGISTRY}/openshell-conformance-workload:dev" >/dev/null

# The digest from the registry: a template must name the one it serves.
cat > "${OUT}/conformance.env" <<ENV
CONFORMANCE_IMAGE=${REGISTRY}/openshell-conformance-workload:dev@$("${CRANE}" digest "${REGISTRY}/openshell-conformance-workload:dev")
ENV
cat "${OUT}/conformance.env"
