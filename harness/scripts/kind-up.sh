#!/usr/bin/env bash
# Substrate on a kind cluster, ready for the gateway: the install with the
# micro-VM class, the OpenShell worker pool and the atespace. The egress of
# the install verifies an https origin against a ConfigMap of this script:
# the launch CA, which signs the certificate of the driver's endpoint, and a
# copy of the public roots of the egress image. Steps already done are
# skipped, except two. A rerun makes that copy again. A rerun gives the pool
# the POOL_REPLICAS and the WORKER_MEMORY that are set, and a change of the
# memory replaces the workers.
#
#   harness/scripts/kind-up.sh
#
# Environment: WORK (default $HOME/openshell-substrate; the Substrate clone,
# bin/, logs/ and egress-roots/ live under it), SUBSTRATE_REF (default the commit in substrate.rev),
# SUBSTRATE_RELEASE (a release tag such as v1.1.0-rc.3: the install takes the
# images that the release published and builds none, and SUBSTRATE_REF
# defaults to the tag),
# ATESPACE (default ate-openshell-microvm), POOL_REPLICAS (the workers of the
# pool; each runs one sandbox), WORKER_MEMORY (the memory of a worker, in whole
# gibibytes; a new pool has 2 workers of 2Gi, and a pool that exists keeps the
# one that is not set), POST_KIND_HOOK (a script run once the cluster exists,
# for a host firewall that blocks the kind bridge).
set -o errexit -o nounset -o pipefail
shopt -s inherit_errexit
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
# shellcheck source=harness/scripts/pins.sh
. "$REPO/harness/scripts/pins.sh"
# shellcheck source=harness/scripts/pki-lib.sh
. "$REPO/harness/scripts/pki-lib.sh"
SUBSTRATE_RELEASE=${SUBSTRATE_RELEASE:-}
SUBSTRATE_REF=${SUBSTRATE_REF:-${SUBSTRATE_RELEASE:-$SUBSTRATE_REV}}
RELEASE_REPO=ghcr.io/agent-substrate/substrate
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
POST_KIND_HOOK=${POST_KIND_HOOK:+$(realpath "$POST_KIND_HOOK")}
INGRESS_CLIENT_ID=spiffe://cluster.local/ns/ate-system/sa/atenet-client
POOL=openshell-microvm
SUBSTRATE=$WORK/substrate
LOGS=$WORK/logs
ROOTS=$WORK/egress-roots
BUNDLE=openshell-egress-roots
mkdir -p "$WORK/bin" "$LOGS"
export PATH=$WORK/bin:$PATH
export GOFLAGS=-buildvcs=false

step() { printf '\n== %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
fail() { echo "FAILED: $*" >&2; exit 1; }
wait_for() {  # seconds what command...
  local deadline=$(( $(date +%s) + $1 )); local what=$2; shift 2
  until "$@"; do [ "$(date +%s)" -lt "$deadline" ] || fail "$what did not happen within the wait"; sleep 5; done
}

step "host"
[ -e /dev/kvm ] || fail "no /dev/kvm: the micro-VM class needs KVM"
for t in docker kind kubectl go jq curl envsubst openssl; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
need_openssl3
echo "arch $(uname -m), page size $(getconf PAGESIZE), $(nproc) cpus, $(free -g | awk '/^Mem/ {print $2}') GiB"

step "substrate at $SUBSTRATE_REF"
if [ ! -d "$SUBSTRATE/.git" ]; then
  git clone -q https://github.com/agent-substrate/substrate.git "$SUBSTRATE"
  git -C "$SUBSTRATE" remote rename origin upstream
fi
# A full commit id that the clone has needs no fetch, so a rerun does not
# depend on GitHub.
have=$(git -C "$SUBSTRATE" rev-parse -q --verify "$SUBSTRATE_REF^{commit}" || true)
[ "$have" = "$SUBSTRATE_REF" ] || git -C "$SUBSTRATE" fetch -q upstream
git -C "$SUBSTRATE" checkout -q --detach "$SUBSTRATE_REF^{commit}"
REV=$(git -C "$SUBSTRATE" rev-parse --short HEAD)
echo "substrate $(git -C "$SUBSTRATE" log -1 --format='%h %s')"
(cd "$SUBSTRATE" && go build -o "$WORK/bin/kubectl-ate" ./cmd/kubectl-ate)
cd "$SUBSTRATE"

step "kind cluster"
if kind get clusters 2>/dev/null | grep -qx kind; then
  echo "cluster exists"
else
  hack/create-kind-cluster.sh > "$LOGS/kind-create.log" 2>&1 || { tail -20 "$LOGS/kind-create.log"; fail "create-kind-cluster"; }
fi
[ -z "$POST_KIND_HOOK" ] || bash "$POST_KIND_HOOK"
docker exec kind-control-plane crictl pull registry.k8s.io/pause:3.10 >/dev/null 2>&1 ||
  fail "the kind node has no egress; let the kind bridge forward (POST_KIND_HOOK)"
docker exec kind-control-plane test -e /dev/kvm || fail "the kind node has no /dev/kvm"
echo "node egress and /dev/kvm ok"

step "launch CA"
if [ ! -f "$ROOTS/ca.crt" ] || [ ! -f "$ROOTS/ca.key" ]; then
  # The CA signs for the names of the atespace only.
  err=$(
    umask 077
    mkdir -p "$ROOTS"
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 365 -subj "/CN=openshell launch CA" \
      -addext "basicConstraints=critical,CA:TRUE" -addext "nameConstraints=critical,permitted;DNS:${ATESPACE}.svc.cluster.local" \
      -keyout "$ROOTS/ca.key" -out "$ROOTS/ca.crt" 2>&1
  ) || fail "openssl made no launch CA: $err"
fi
ca_lasts "$ROOTS/ca.crt" "launch CA"
echo "$ROOTS/ca.crt"
bundle() {  # file: the ConfigMap of the egress, with the certificates of the file
  # A client-side apply copies the file into an annotation, which holds 256 KiB.
  kubectl -n ate-system create configmap "$BUNDLE" --from-file=ca.crt="$1" --dry-run=client -o yaml |
    kubectl apply --server-side --force-conflicts -f - >/dev/null
}

step "ate-system"
if kubectl -n ate-system get deploy ate-api-server >/dev/null 2>&1; then
  installed=$(cat "$WORK/installed-rev" 2>/dev/null || echo unknown)
  echo "present, installed from $installed"
  [[ $(git rev-parse HEAD) == "${installed:-unknown}"* ]] || fail "this checkout is $REV: kind delete cluster to reinstall"
  mounted=$(kubectl -n ate-system get deploy atenet-egress \
    -o jsonpath='{.spec.template.spec.volumes[?(@.name=="egress-upstream-ca")].configMap.name}')
  [ "$mounted" = "$BUNDLE" ] || fail "the egress of this install does not mount the ConfigMap $BUNDLE: kind delete cluster to reinstall"
else
  # The deploy checks the ConfigMap before it applies anything, and it is
  # stricter about a certificate than the egress: the launch CA alone.
  kubectl get namespace ate-system >/dev/null 2>&1 || kubectl create namespace ate-system >/dev/null
  bundle "$ROOTS/ca.crt"
  # The pool of an API server follows the CPUs of the host, and the install's
  # Postgres takes 100 connections for the two servers.
  api_pool=$(nproc)
  ((api_pool <= 40)) || api_pool=40
  images=()
  [ -z "$SUBSTRATE_RELEASE" ] || images=(--image-repo "$RELEASE_REPO" --image-tag "$SUBSTRATE_RELEASE")
  go run ./cmd/ate-setup --kind --credential-provider='{"name":"k8s.io"}' "${images[@]}" deploy ate-system \
    --sandbox-classes=microvm --ingress-allowed-spiffe-ids="$INGRESS_CLIENT_ID" \
    --ateapi-postgres-pool-max-conns="$api_pool" \
    --egress-upstream-ca-bundle-configmap="$BUNDLE" > "$LOGS/install.log" 2>&1 ||
    { tail -30 "$LOGS/install.log"; fail "ate-setup deploy ate-system"; }
  echo "$REV" > "$WORK/installed-rev"
fi
kubectl -n ate-system wait --for=condition=Available deploy --all --timeout=600s >/dev/null
settled() {
  local pods; pods=$(kubectl -n ate-system get pods --no-headers) || return 1
  [ -z "$(awk '$3 != "Running" && $3 != "Completed"' <<<"$pods")" ]
}
wait_for 300 "ate-system pods" settled
kubectl get sandboxconfig microvm >/dev/null || fail "no SandboxConfig microvm"
echo "ate-system up; microvm SandboxConfig version $(kubectl get sandboxconfig microvm -o jsonpath='{.spec.defaultVersion}')"

step "egress roots"
# The ConfigMap is in the place of the public roots of the egress, for each
# https rule of the install, so it also gets a copy of them.
kubectl -n ate-system exec deploy/atenet-egress -c envoy -- cat /etc/ssl/certs/ca-certificates.crt > "$ROOTS/public.pem" ||
  fail "no public roots from the envoy container of atenet-egress"
{ cat "$ROOTS/public.pem"; echo; cat "$ROOTS/ca.crt"; } > "$ROOTS/bundle.pem"
bundle "$ROOTS/bundle.pem"
echo "ConfigMap $BUNDLE: $(grep -c 'BEGIN CERTIFICATE' "$ROOTS/bundle.pem") certificates"

step "worker pool and atespace"
pool=$(kubectl -n "$ATESPACE" get workerpool "$POOL" --ignore-not-found -o json)
if [ -n "$pool" ]; then
  echo "pool exists; it keeps its worker image"
  ATEWORKER_MICROVM_IMAGE=$(jq -r .spec.workerImage <<<"$pool")
  POOL_REPLICAS=${POOL_REPLICAS:-$(jq -r .spec.replicas <<<"$pool")}
  WORKER_MEMORY=${WORKER_MEMORY:-$(jq -r .spec.template.resources.limits.memory <<<"$pool")}
else
  if [ -n "$SUBSTRATE_RELEASE" ]; then
    # shellcheck source=harness/scripts/crane.sh
    . "$REPO/harness/scripts/crane.sh"
    digest=$("$CRANE" digest "$RELEASE_REPO/ateworker-microvm:$SUBSTRATE_RELEASE") ||
      fail "no ateworker-microvm image of $SUBSTRATE_RELEASE in $RELEASE_REPO"
    ATEWORKER_MICROVM_IMAGE=$RELEASE_REPO/ateworker-microvm@$digest
  else
    go run ./cmd/ate-setup --kind publish worker-images > "$LOGS/worker-images.out" 2> "$LOGS/worker-images.err" ||
      { cat "$LOGS/worker-images.err"; fail "publish worker-images"; }
    ATEWORKER_MICROVM_IMAGE=$(grep -oE -m1 '[^ ]*ateworker-microvm[^ ]*@sha256:[0-9a-f]{64}' "$LOGS/worker-images.out") ||
      { cat "$LOGS/worker-images.out"; fail "no ateworker-microvm ref in the publish output"; }
  fi
  POOL_REPLICAS=${POOL_REPLICAS:-2} WORKER_MEMORY=${WORKER_MEMORY:-2Gi}
fi
# The wait below compares the text, and Kubernetes writes 2048Mi as 2Gi.
[[ $WORKER_MEMORY =~ ^[1-9][0-9]*Gi$ ]] || fail "WORKER_MEMORY=$WORKER_MEMORY: give whole gibibytes, as 4Gi"
export ATEWORKER_MICROVM_IMAGE POOL_REPLICAS WORKER_MEMORY
"$REPO/harness/scripts/render.sh" "$REPO/harness/manifests/openshell-microvm-pool.yaml.tmpl" | kubectl apply -f - >/dev/null
kubectl-ate get atespace "$ATESPACE" >/dev/null 2>&1 || kubectl-ate create atespace "$ATESPACE" >/dev/null
# The controller gives the pool to the Deployment of its workers, and the
# wait for the workers must not pass on the ones from before.
given() {
  local workers
  workers=$(kubectl -n "$ATESPACE" get deployment "$POOL" --ignore-not-found \
    -o jsonpath='{.spec.replicas} {.spec.template.spec.containers[?(@.name=="worker")].resources.limits.memory}') || return 1
  [ "$workers" = "$POOL_REPLICAS $WORKER_MEMORY" ]
}
wait_for 120 "a Deployment of $POOL_REPLICAS workers with $WORKER_MEMORY" given
kubectl -n "$ATESPACE" rollout status deployment "$POOL" --timeout=600s >/dev/null
# The list has the workers of each namespace: POD is <namespace>/<pod>.
active() {
  kubectl-ate get workers 2>/dev/null |
    awk -v pool="$POOL" -v pods="$ATESPACE/" '$2 == pool && $3 == "WORKER_STATE_ACTIVE" && index($7, pods) == 1' | wc -l
}
workers_active() { [ "$(active)" -eq "$POOL_REPLICAS" ]; }
wait_for 600 "$POOL_REPLICAS active workers" workers_active
echo "workers: $(active) active"

step "done"
