#!/usr/bin/env bash
# Build the helpdesk image, and write its digest to out/helpdesk.env.
#
#   examples/helpdesk/build.sh
#
# Environment: REGISTRY (default localhost:5001, the registry of kind-up.sh).
set -o errexit -o nounset -o pipefail
shopt -s inherit_errexit
# Same inputs, same digest: BuildKit stamps the build time into the image and
# records file mtimes, and a new digest means a new template.
export SOURCE_DATE_EPOCH=0
REGISTRY=${REGISTRY:-localhost:5001}

HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "${HERE}/../.." && pwd)
OUT=${REPO}/out
CTX=${OUT}/helpdesk
for t in docker go; do command -v "$t" >/dev/null || { echo "$t is not on PATH" >&2; exit 1; }; done
mkdir -p "${CTX}"

# shellcheck source=harness/scripts/crane.sh
. "${REPO}/harness/scripts/crane.sh"

cp "${HERE}"/{Dockerfile,agent.py} "${CTX}/"
find "${CTX}" -maxdepth 1 -type f -exec touch -d @0 {} +
docker build -q --provenance=false --sbom=false \
  -t "${REGISTRY}/helpdesk-sandbox:dev" "${CTX}" >/dev/null
docker push -q "${REGISTRY}/helpdesk-sandbox:dev" >/dev/null

# The digest from the registry: a template must name the one it serves.
cat > "${OUT}/helpdesk.env" <<ENV
SANDBOX_IMAGE=${REGISTRY}/helpdesk-sandbox:dev@$("${CRANE}" digest "${REGISTRY}/helpdesk-sandbox:dev")
ENV
cat "${OUT}/helpdesk.env"
