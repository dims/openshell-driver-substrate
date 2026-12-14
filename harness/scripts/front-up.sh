#!/usr/bin/env bash
# The front of the supervisor pool, as a pod in the namespace
# openshell-supervisor of the harness cluster: the image of front/, its
# Deployment and Service, and the two NetworkPolicies that let Substrate's
# egress reach the front and the front reach the members. It ends when the
# new front has an answer of the driver's API. gateway-up.sh runs this script
# last. Before that it makes the namespace, the Secrets openshell-front-tls
# (the front's server certificate) and openshell-front-client (its client
# certificate for the driver), and the ConfigMap openshell-front-trust
# (agent-client-ca.crt and driver-ca.crt).
#
#   DRIVER_FRONT_API=<host>:<port> harness/scripts/front-up.sh
#
# Environment: DRIVER_FRONT_API (the driver's API for the front; the host is
# the name in the certificate of that API), FRONT_TEST_CONTROL (true: the
# image is a build with the cargo feature test-control, which has the control
# FRONT_KEEP_OLDER_PAIRS for a test; default false, the product image, which
# does not start with that control), WORK (default $HOME/openshell-substrate),
# REGISTRY (default localhost:5001).
set -o errexit -o nounset -o pipefail
shopt -s inherit_errexit
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
DIR=$WORK/gateway
REGISTRY=${REGISTRY:-localhost:5001}
NAMESPACE=openshell-supervisor
mkdir -p "$DIR"
render() { "$REPO/harness/scripts/render.sh" "$1"; }

step() { printf '\n== %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
fail() { echo "FAILED: $*" >&2; exit 1; }

# The two images come from one Dockerfile. START matches the end of the
# start line of the front of each.
case ${FRONT_TEST_CONTROL:-false} in
  false) FEATURES='' IMAGE=$REGISTRY/openshell-front:dev START=' test_control=off$' ;;
  true) FEATURES=test-control IMAGE=$REGISTRY/openshell-front:dev-test-control START=' keep_older_pairs=(true|false)$' ;;
  *) fail "FRONT_TEST_CONTROL must be true or false, and it is '$FRONT_TEST_CONTROL'" ;;
esac

step "front: tools and the objects of gateway-up.sh"
for t in docker kubectl go jq; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[[ ${DRIVER_FRONT_API:-} =~ ^[A-Za-z0-9.-]+:[0-9]+$ ]] || fail "DRIVER_FRONT_API must be host:port, and it is '${DRIVER_FRONT_API:-}'"
export DRIVER_FRONT_API
has() {  # kind name key: the object has a value for the key
  [ -n "$(kubectl -n "$NAMESPACE" get "$1" "$2" -o "jsonpath={.data.${3//./\\.}}" 2>/dev/null || true)" ]
}
for secret in openshell-front-tls openshell-front-client; do
  for key in tls.crt tls.key; do
    has secret "$secret" "$key" || fail "no $key in the Secret $secret of $NAMESPACE: gateway-up.sh makes it"
  done
done
for key in agent-client-ca.crt driver-ca.crt; do
  has configmap openshell-front-trust "$key" || fail "no $key in the ConfigMap openshell-front-trust of $NAMESPACE: gateway-up.sh makes it"
done

step "front image"
docker build -q --provenance=false --sbom=false --build-arg "FEATURES=$FEATURES" \
  -f "$REPO/harness/gateway/front.Dockerfile" -t "$IMAGE" "$REPO/front" >/dev/null || fail "the build of the front image"
docker push -q "$IMAGE" >/dev/null || fail "the push of $IMAGE"
# shellcheck source=harness/scripts/crane.sh
. "$REPO/harness/scripts/crane.sh"
digest=$("$CRANE" digest "$IMAGE") || fail "no digest of $IMAGE in the registry"
export FRONT_IMAGE=$IMAGE@$digest
echo "$FRONT_IMAGE"

step "front pod"
# The front reads its certificates at its start only, so each run is one
# rollout: the pod template names the run.
FRONT_RUN=$(date -u +%Y%m%dT%H%M%SZ)-$$
export FRONT_RUN
render "$REPO/harness/gateway/front.yaml.tmpl" > "$DIR/front.yaml" || fail "the render of front.yaml.tmpl"
kubectl apply -f "$DIR/front.yaml" >/dev/null || fail "kubectl did not apply $DIR/front.yaml"
kubectl -n "$NAMESPACE" rollout status deploy/openshell-front --timeout=180s >/dev/null || {
  kubectl -n "$NAMESPACE" get pods -l app=openshell-front -o wide || true
  kubectl -n "$NAMESPACE" logs deploy/openshell-front --tail=40 || true
  fail "the front pod did not come up"
}

step "front: the driver API"
# The front asks the driver at its start, and its log has this line after the
# first good answer. The log is the one of the pod of this run.
front_pod() {  # name, UID and restart count of the one ready pod of this run that does not stop
  kubectl -n "$NAMESPACE" get pods -l app=openshell-front -o json |
    jq -r --arg run "$FRONT_RUN" --arg image "$FRONT_IMAGE" '
      [.items[] | select(.metadata.annotations["openshell-front/run"] == $run and .metadata.deletionTimestamp == null)]
      | select(length == 1) | .[0]
      | select(.spec.containers[0].image == $image)
      | select(([.status.conditions[]? | select(.type == "Ready") | .status] | first) == "True")
      | "\(.metadata.name) \(.metadata.uid) \([.status.containerStatuses[]?.restartCount] | add // 0)"'
}
pod=$(front_pod) || fail "kubectl did not list the pods of the front"
[ -n "$pod" ] || {
  kubectl -n "$NAMESPACE" get pods -l app=openshell-front -o wide || true
  fail "the front has not one ready pod of the run $FRONT_RUN with the image $FRONT_IMAGE"
}
name=${pod%% *}
# The pod runs the build that this run names: the start line of a product
# build says that it has no test control, and the other build names the control.
log=$(kubectl -n "$NAMESPACE" logs "$name") || fail "kubectl did not read the log of $name"
line=$(grep -m1 ' event=listening ' <<<"$log") || fail "the log of $name has no start line"
[[ $line =~ $START ]] || fail "the start line of the front does not match '$START': $line"
reached() {
  local log
  log=$(kubectl -n "$NAMESPACE" logs "$name" 2>/dev/null) || return 1
  grep -q 'event=driver_api result=ok' <<<"$log"
}
end=$((SECONDS + 60))
until reached; do
  if [ "$SECONDS" -ge "$end" ]; then
    kubectl -n "$NAMESPACE" logs "$name" --tail=20 || true
    fail "the front got no answer of the driver API $DRIVER_FRONT_API in 60 s"
  fi
  sleep 1
done
[ "$(front_pod)" = "$pod" ] || fail "the pod of the front changed or started again during the wait: it was $pod"
echo "front pod $pod"
echo "front openshell-front.$NAMESPACE.svc.cluster.local:8443, driver API $DRIVER_FRONT_API"
