#!/usr/bin/env bash
# Build the runtime image, then the image OpenShell's conformance tests run
# their sandboxes from on top of it, and write its digest to
# out/conformance.env.
#
#   REGISTRY=localhost:5001 harness/conformance/build.sh
#
# Knobs: REGISTRY (required), OPENSHELL_VERSION and OPENSHELL_REGISTRY (as
# runtime/build.sh).
set -o errexit -o nounset -o pipefail
shopt -s inherit_errexit
REGISTRY=${REGISTRY:?e.g. localhost:5001}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "${HERE}/../.." && pwd)
OUT=${REPO}/out
REGISTRY=${REGISTRY} "${REPO}/runtime/build.sh"
# shellcheck source=/dev/null  # RUNTIME_IMAGE
. "${OUT}/runtime.env"
CRANE=${OUT}/bin/crane  # installed by runtime/build.sh

docker build -q --provenance=false --sbom=false \
  --build-arg "RUNTIME_IMAGE=${RUNTIME_IMAGE}" \
  -t "${REGISTRY}/openshell-conformance-workload:dev" "${HERE}" >/dev/null
docker push -q "${REGISTRY}/openshell-conformance-workload:dev" >/dev/null

# The digest from the registry: a template must name the one it serves.
cat > "${OUT}/conformance.env" <<ENV
CONFORMANCE_IMAGE=${REGISTRY}/openshell-conformance-workload:dev@$("${CRANE}" digest "${REGISTRY}/openshell-conformance-workload:dev")
ENV
cat "${OUT}/conformance.env"
