#!/usr/bin/env bash
# Build and push the image OpenShell's conformance tests run their sandboxes
# from, and write its digest to out/conformance.env. Needs the runtime image
# of runtime/build.sh.
#
#   REGISTRY=localhost:5001 harness/conformance/build.sh
set -o errexit -o nounset -o pipefail
shopt -s inherit_errexit
REGISTRY=${REGISTRY:?e.g. localhost:5001}
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "${HERE}/../.." && pwd)
OUT=${REPO}/out
[ -f "${OUT}/runtime.env" ] || { echo "no out/runtime.env: run runtime/build.sh" >&2; exit 1; }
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
