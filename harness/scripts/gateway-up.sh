#!/usr/bin/env bash
# The OpenShell gateway with this driver linked in, as a pod in the harness cluster,
# the members of its supervisor pool in the namespace openshell-supervisor,
# the front of that pool (front-up.sh), the CA of the front and the CA of the
# client certificates of the agents,
# the Services the actors dial, the access policy the driver needs, the images
# the driver puts into each actor, the certificate of the driver's endpoint
# from the launch CA of kind-up.sh, and the openshell CLI on this host. Needs a
# cluster from kind-up.sh and an image for the sandboxes that name none, from
# harness/conformance/build.sh or examples/helpdesk/build.sh. Rerun after any
# of them changes.
#
#   harness/scripts/gateway-up.sh
#
# Environment: WORK (default $HOME/openshell-substrate), SUBSTRATE_DIR (the
# Substrate clone the driver build reads its proto from, default
# $WORK/substrate), REGISTRY (default localhost:5001), ATESPACE (default
# ate-openshell-microvm), OPENSHELL_VERSION
# (the image tag of the commit Cargo.toml pins, which the gateway is a build
# of: that commit, the default, or its release version; with a release
# version the gateway reports it, and cargo's checkout of OpenShell gets the
# tag of the release), OPENSHELL_REGISTRY
# (default quay.io/ai-openshell; its supervisor and sandbox images are
# mirrored into REGISTRY for this
# platform only, so run this on the architecture the cluster runs),
# OPENSHELL_CLI_DIR (a directory with the CLI tarball and
# openshell-checksums-sha256.txt, in place of the download of a release or
# the build of a commit), HOST_GATEWAY_IP (the
# address a sandbox reaches as host.openshell.internal; default the IPv4
# gateway of the Docker network kind, which is this host), DEFAULT_IMAGE (the
# image of a sandbox
# that names none, by digest; default the image of harness/conformance/build.sh
# when out/conformance.env exists, otherwise the one of out/helpdesk.env),
# LARGEST_MEMORY (the memory of the largest sandbox the driver accepts,
# default 1Gi; a larger one needs workers with more WORKER_MEMORY, which
# kind-up.sh sets), WORKLOAD_UID and WORKLOAD_GID (the identity of the
# workload in each sandbox, default 1000 and the uid), and FRONT_TEST_CONTROL
# (front-up.sh says what it is).
set -o errexit -o nounset -o pipefail
shopt -s inherit_errexit
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
DIR=$WORK/gateway
ROOTS=$WORK/egress-roots
REGISTRY=${REGISTRY:-localhost:5001}
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
# shellcheck source=harness/scripts/pins.sh
. "$REPO/harness/scripts/pins.sh"
# shellcheck source=harness/scripts/pki-lib.sh
. "$REPO/harness/scripts/pki-lib.sh"
OPENSHELL_VERSION=${OPENSHELL_VERSION:-$OPENSHELL_REV}
OPENSHELL_REGISTRY=${OPENSHELL_REGISTRY:-quay.io/ai-openshell}
export GATEWAY_PORT=17670 GATEWAY_HEALTH_PORT=17671 LAUNCH_PORT=17790 LAUNCH_AUDIENCE=openshell-driver-substrate
export GATEWAY_HOST=openshell-gateway.${ATESPACE}.svc.cluster.local LAUNCH_HOST=openshell-driver.${ATESPACE}.svc.cluster.local
# The front as an actor dials it, and the port where the driver answers the front.
export FRONT_HOST=openshell-front.openshell-supervisor.svc.cluster.local FRONT_PORT=8443 FRONT_API_PORT=8444
# The name of the front in its client certificate: the driver answers a
# client with this name only. The driver never resolves this name.
export FRONT_CLIENT_NAME=openshell-front-client.internal
export LARGEST_MEMORY=${LARGEST_MEMORY:-1Gi}
export WORKLOAD_UID=${WORKLOAD_UID:-1000}
export WORKLOAD_GID=${WORKLOAD_GID:-$WORKLOAD_UID}
mkdir -p "$DIR/pki" "$WORK/bin"
export PATH=$WORK/bin:$PATH
render() { "$REPO/harness/scripts/render.sh" "$1"; }

step() { printf '\n== %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
fail() { echo "FAILED: $*" >&2; exit 1; }

step "tools"
for t in docker kubectl kubectl-ate cargo go git openssl curl python3; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
need_openssl3
# The network has an IPv6 gateway too.
HOST_GATEWAY_IP=${HOST_GATEWAY_IP:-$(docker network inspect kind -f '{{range .IPAM.Config}}{{println .Gateway}}{{end}}' | grep -m1 -E '^[0-9.]+$' || true)}
[ -n "$HOST_GATEWAY_IP" ] || fail "the Docker network kind has no IPv4 gateway: set HOST_GATEWAY_IP"
[[ $HOST_GATEWAY_IP =~ ^[0-9]+(\.[0-9]+){3}$ ]] || fail "HOST_GATEWAY_IP must be an IPv4 address, and it is $HOST_GATEWAY_IP"
export HOST_GATEWAY_IP
# shellcheck source=/dev/null  # CONFORMANCE_IMAGE
[ ! -f "$REPO/out/conformance.env" ] || . "$REPO/out/conformance.env"
# shellcheck source=/dev/null  # SANDBOX_IMAGE
[ ! -f "$REPO/out/helpdesk.env" ] || . "$REPO/out/helpdesk.env"
DEFAULT_IMAGE=${DEFAULT_IMAGE:-${CONFORMANCE_IMAGE:-${SANDBOX_IMAGE:-}}}
[ -n "$DEFAULT_IMAGE" ] || fail "no image for a sandbox that names none: run harness/conformance/build.sh or examples/helpdesk/build.sh"
export DEFAULT_IMAGE
# shellcheck source=harness/scripts/crane.sh
. "$REPO/harness/scripts/crane.sh"

step "openshell CLI"
main_build=''
[[ ! $OPENSHELL_VERSION =~ ^[0-9a-f]{40}$ ]] || main_build=1
# The gateway is a build of the pin, so the CLI and the images are of it too.
pinned=$OPENSHELL_VERSION
if [ -z "$main_build" ]; then
  pinned=$(git ls-remote https://github.com/ai-openshell/openshell "refs/tags/v$OPENSHELL_VERSION" "refs/tags/v$OPENSHELL_VERSION^{}" |
    sort -k2 | tail -n 1 | cut -f1) || fail "no read of the tag v$OPENSHELL_VERSION of OpenShell"
fi
[ "$pinned" = "$OPENSHELL_REV" ] || fail "OPENSHELL_VERSION=$OPENSHELL_VERSION is not the commit $OPENSHELL_REV that Cargo.toml pins"
is_version() {  # version text, a clone of OpenShell (default $WORK/openshell): of OPENSHELL_VERSION
  if [ -n "$main_build" ]; then built_at "$1" "$OPENSHELL_VERSION" "${2:-$WORK/openshell}"; else [[ $1 == *" $OPENSHELL_VERSION" ]]; fi
}
# The copy of an earlier run with another OPENSHELL_VERSION.
if [ -x "$WORK/bin/openshell" ] && ! is_version "$("$WORK/bin/openshell" --version)"; then rm -f "$WORK/bin/openshell"; fi
if ! command -v openshell >/dev/null; then
  if [ -n "${OPENSHELL_CLI_DIR:-}" ] || [ -z "$main_build" ]; then
    arch=$(uname -m | sed -e 's/arm64/aarch64/')
    tgz=openshell-${arch}-unknown-linux-musl.tar.gz
    sums=openshell-checksums-sha256.txt
    if [ -n "${OPENSHELL_CLI_DIR:-}" ]; then
      cp "$OPENSHELL_CLI_DIR/$tgz" "$OPENSHELL_CLI_DIR/$sums" "$DIR/"
    else
      base=https://github.com/ai-openshell/openshell/releases/download/v$OPENSHELL_VERSION
      curl -fsSL -o "$DIR/$tgz" "$base/$tgz"
      curl -fsSL -o "$DIR/$sums" "$base/$sums"
    fi
    grep " $tgz\$" "$DIR/$sums" | sed "s| .*| $DIR/$tgz|" | sha256sum -c --quiet -
    tar -xzf "$DIR/$tgz" -C "$WORK/bin" --no-same-owner
    find "$WORK/bin" -mindepth 2 -type f -name openshell -exec mv -f {} "$WORK/bin/openshell" \;
  else
    # No release keeps the CLI of a main build: the rolling dev release has
    # the CLI of the newest commit only. conformance.sh uses the same clone.
    src=$WORK/openshell
    echo "building the openshell CLI from source at ${OPENSHELL_VERSION:0:9}"
    [ -d "$src/.git" ] || git clone -q https://github.com/ai-openshell/openshell.git "$src"
    git -C "$src" cat-file -e "$OPENSHELL_VERSION^{commit}" 2>/dev/null || git -C "$src" fetch -q origin
    git -C "$src" checkout -q --detach "$OPENSHELL_VERSION"
    # A build for a target that the environment names writes to another place.
    rm -f "$src/target/release/openshell"
    cargo build -q --release --locked --manifest-path "$src/Cargo.toml" --target-dir "$src/target" -p openshell-cli --bin openshell \
      > "$DIR/cli-build.log" 2>&1 || { tail -20 "$DIR/cli-build.log"; fail "the build of the openshell CLI"; }
    cp "$src/target/release/openshell" "$WORK/bin/openshell"
  fi
fi
cli=$(openshell --version)
echo "$cli"
is_version "$cli" || fail "the openshell CLI on PATH is not $OPENSHELL_VERSION"

step "gateway image"
# The driver's build.rs reads the proto from this clone, which kind-up.sh made.
export SUBSTRATE_DIR=${SUBSTRATE_DIR:-$WORK/substrate}
cargo fetch -q --locked --manifest-path "$REPO/gateway/Cargo.toml" || fail "cargo fetch for the gateway"
core=$(cargo metadata --locked --offline --format-version 1 --manifest-path "$REPO/gateway/Cargo.toml" | python3 -c '
import json, os, sys
paths = [p["manifest_path"] for p in json.load(sys.stdin)["packages"] if p["name"] == "openshell-core"]
assert len(paths) == 1
print(os.path.dirname(paths[0]))') || fail "cargo metadata names no one package openshell-core"
checkout=$(git -C "$core" rev-parse --show-toplevel) || fail "$core is in no Git checkout"
[ "$(git -C "$checkout" rev-parse HEAD)" = "$OPENSHELL_REV" ] || fail "$checkout is not at $OPENSHELL_REV"
# OpenShell's build takes its version from the Git tags of its source, and
# cargo's checkout of that source has none. With the tag of the release there,
# the gateway reports the release, as upstream's build of the commit does.
if [ -z "$main_build" ]; then
  git -C "$checkout" fetch -q --no-tags https://github.com/ai-openshell/openshell "refs/tags/v$OPENSHELL_VERSION:refs/tags/v$OPENSHELL_VERSION" ||
    fail "no fetch of the tag v$OPENSHELL_VERSION into $checkout"
  [ "$(git -C "$checkout" rev-parse "v$OPENSHELL_VERSION^{commit}")" = "$OPENSHELL_REV" ] ||
    fail "the tag v$OPENSHELL_VERSION in $checkout is not at $OPENSHELL_REV"
fi
build_gateway() {
  # A build for a target that the environment names writes to another place.
  rm -f "$REPO/gateway/target/release/openshell-gateway-substrate"
  cargo build -q --release --locked --features vendored-z3 --manifest-path "$REPO/gateway/Cargo.toml" --target-dir "$REPO/gateway/target" \
    > "$DIR/gateway-build.log" 2>&1 || { tail -20 "$DIR/gateway-build.log"; fail "the build of the gateway"; }
  gateway=$("$REPO/gateway/target/release/openshell-gateway-substrate" --version)
}
build_gateway
# cargo does not build OpenShell again for a new tag in its checkout, so the
# target of an earlier build keeps the version of that build.
if [ -z "$main_build" ] && ! is_version "$gateway"; then
  cargo clean -q --release -p openshell-core --manifest-path "$REPO/gateway/Cargo.toml" --target-dir "$REPO/gateway/target" ||
    fail "cargo clean of openshell-core"
  build_gateway
fi
echo "$gateway"
# cargo's checkout keeps the tag of an earlier build of the release, and a
# build of the commit then reports the release.
is_version "$gateway" "$checkout" || fail "the gateway is not a build of OpenShell $OPENSHELL_VERSION"
mkdir -p "$DIR/image"
cp "$REPO/gateway/target/release/openshell-gateway-substrate" "$DIR/image/"
cp "$REPO/harness/gateway/gateway.Dockerfile" "$DIR/image/Dockerfile"
docker build -q --provenance=false --sbom=false -t "$REGISTRY/openshell-gateway-substrate:dev" "$DIR/image" >/dev/null
docker push -q "$REGISTRY/openshell-gateway-substrate:dev" >/dev/null
GATEWAY_IMAGE=$REGISTRY/openshell-gateway-substrate:dev@$("$CRANE" digest "$REGISTRY/openshell-gateway-substrate:dev")
export GATEWAY_IMAGE
echo "$GATEWAY_IMAGE"

step "agent and OpenShell images"
# Same inputs, same digest: a new digest means a new template.
SOURCE_DATE_EPOCH=0 docker build -q --provenance=false --sbom=false -f "$REPO/agent/Dockerfile" \
  -t "$REGISTRY/openshell-substrate-agent:dev" "$REPO" >/dev/null
docker push -q "$REGISTRY/openshell-substrate-agent:dev" >/dev/null
platform=linux/$(uname -m | sed -e 's/x86_64/amd64/' -e 's/aarch64/arm64/')
mirror() {  # name: OpenShell's image of the name, in REGISTRY, by digest
  local to=$REGISTRY/openshell-$1:$OPENSHELL_VERSION
  "$CRANE" copy --platform "$platform" "$OPENSHELL_REGISTRY/$1:$OPENSHELL_VERSION" "$to" >/dev/null
  echo "$to@$("$CRANE" digest "$to")"
}
AGENT_IMAGE=$REGISTRY/openshell-substrate-agent:dev@$("$CRANE" digest "$REGISTRY/openshell-substrate-agent:dev")
OPENSHELL_SUPERVISOR_IMAGE=$(mirror supervisor)
OPENSHELL_SANDBOX_IMAGE=$(mirror sandbox)
export AGENT_IMAGE OPENSHELL_SUPERVISOR_IMAGE OPENSHELL_SANDBOX_IMAGE
echo "$AGENT_IMAGE"
echo "$OPENSHELL_SUPERVISOR_IMAGE"
echo "$OPENSHELL_SANDBOX_IMAGE"

step "gateway TLS and JWT keys, the driver's key and certificate"
# Before a secret changes: each CA of an earlier run lasts.
[ -f "$ROOTS/ca.key" ] || fail "no launch CA in $ROOTS: run kind-up.sh"
ca_lasts "$ROOTS/ca.crt" "launch CA"
for ca in "ca:harness CA" "front-ca:openshell front CA" "agent-client-ca:openshell agent client CA"; do
  [ ! -f "$DIR/pki/${ca%%:*}.crt" ] || ca_lasts "$DIR/pki/${ca%%:*}.crt" "${ca#*:}"
done
if [ ! -f "$DIR/pki/tls.key" ]; then
  (
    cd "$DIR/pki"
    umask 077
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 365 -subj "/CN=openshell harness CA" \
      -addext "basicConstraints=critical,CA:TRUE" -keyout ca.key -out ca.crt 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$GATEWAY_HOST" -keyout tls.key -out tls.csr 2>/dev/null
    printf 'subjectAltName=DNS:%s,DNS:localhost,IP:127.0.0.1\nextendedKeyUsage=serverAuth\n' "$GATEWAY_HOST" > san.cnf
    openssl x509 -req -in tls.csr -CA ca.crt -CAkey ca.key -CAcreateserial -days 365 -extfile san.cnf -out tls.crt 2>/dev/null
    openssl genpkey -algorithm ed25519 -out signing.pem
    openssl pkey -in signing.pem -pubout -out public.pem
    printf 'kind-1' > kid
  )
fi
# The agents of each actor take a reply from this key only.
[ -f "$DIR/pki/launch.key" ] || (umask 077; openssl rand -hex 32 > "$DIR/pki/launch.key")
# Substrate's egress verifies the endpoint of the agents against the launch CA.
err=$(
  cd "$DIR/pki" && umask 077 &&
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=openshell-driver" -keyout driver.key -out driver.csr 2>&1 &&
    printf 'subjectAltName=DNS:%s\nextendedKeyUsage=serverAuth\n' "$LAUNCH_HOST" > driver.cnf &&
    openssl x509 -req -in driver.csr -CA "$ROOTS/ca.crt" -CAkey "$ROOTS/ca.key" -CAcreateserial -days 365 -extfile driver.cnf -out driver.crt 2>&1
) || fail "openssl made no certificate for the driver: $err"
# The CA signs for the names of the one atespace that kind-up.sh made it for.
openssl verify -CAfile "$ROOTS/ca.crt" "$DIR/pki/driver.crt" >/dev/null 2>&1 ||
  fail "the launch CA does not sign for $LAUNCH_HOST: it is for one atespace. For this one, remove $ROOTS and run kind-up.sh again"
kubectl label namespace "$ATESPACE" ate.dev/api-access=true --overwrite >/dev/null
kubectl -n "$ATESPACE" create secret tls openshell-gateway-tls --cert="$DIR/pki/tls.crt" --key="$DIR/pki/tls.key" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n "$ATESPACE" create secret generic openshell-gateway-jwt --from-file=signing.pem="$DIR/pki/signing.pem" --from-file=public.pem="$DIR/pki/public.pem" --from-file=kid="$DIR/pki/kid" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n "$ATESPACE" create secret generic openshell-driver-key --from-file=launch.key="$DIR/pki/launch.key" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n "$ATESPACE" create secret tls openshell-driver-tls --cert="$DIR/pki/driver.crt" --key="$DIR/pki/driver.key" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl create namespace openshell-supervisor --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n openshell-supervisor create configmap openshell-gateway-ca --from-file=ca.crt="$DIR/pki/ca.crt" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl get clustertrustbundle servicedns.podcert.ate.dev:identity:primary-bundle -o jsonpath='{.spec.trustBundle}' > "$DIR/ctb.crt"
kubectl -n "$ATESPACE" create configmap ate-ca --from-file=ctb.crt="$DIR/ctb.crt" --dry-run=client -o yaml | kubectl apply -f - >/dev/null

step "front CA, agent client CA and the certificates of the front"
# Not the launch CA, which Substrate's egress trusts. The front CA signs the
# two certificates of the front, and its key stays in $DIR/pki. The driver
# signs the client certificate of each agent with the agent client CA.
new_ca() {  # stem subject: a CA in $DIR/pki, made once
  [ -f "$DIR/pki/$1.crt" ] || (
    umask 077
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 365 -subj "/CN=$2" \
      -addext "basicConstraints=critical,CA:TRUE" -keyout "$DIR/pki/$1.key" -out "$DIR/pki/$1.crt" 2>/dev/null
  ) || fail "openssl made no $2"
}
front_leaf() {  # stem subject extension...: a certificate of the front CA in $DIR/pki
  local stem=$1 subject=$2 err
  shift 2
  err=$(
    cd "$DIR/pki" && umask 077 &&
      openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$subject" -keyout "$stem.key" -out "$stem.csr" 2>&1 &&
      printf '%s\n' "$@" > "$stem.cnf" &&
      openssl x509 -req -in "$stem.csr" -CA front-ca.crt -CAkey front-ca.key -CAcreateserial -days 365 -extfile "$stem.cnf" -out "$stem.crt" 2>&1
  ) || fail "openssl made no certificate $stem: $err"
}
new_ca front-ca "openshell front CA"
new_ca agent-client-ca "openshell agent client CA"
front_leaf front openshell-front "subjectAltName=DNS:$FRONT_HOST" extendedKeyUsage=serverAuth
front_leaf front-client openshell-front-client "subjectAltName=DNS:$FRONT_CLIENT_NAME" extendedKeyUsage=clientAuth
kubectl -n "$ATESPACE" create configmap openshell-front-ca --from-file=ca.crt="$DIR/pki/front-ca.crt" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n "$ATESPACE" create secret tls openshell-relay-client-ca --cert="$DIR/pki/agent-client-ca.crt" --key="$DIR/pki/agent-client-ca.key" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n openshell-supervisor create secret tls openshell-front-tls --cert="$DIR/pki/front.crt" --key="$DIR/pki/front.key" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n openshell-supervisor create secret tls openshell-front-client --cert="$DIR/pki/front-client.crt" --key="$DIR/pki/front-client.key" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
# The front verifies an agent with the first and the driver with the second.
kubectl -n openshell-supervisor create configmap openshell-front-trust --from-file=agent-client-ca.crt="$DIR/pki/agent-client-ca.crt" --from-file=driver-ca.crt="$ROOTS/ca.crt" --dry-run=client -o yaml | kubectl apply -f - >/dev/null

step "access policy"
MEMBER=user:system:serviceaccount:${ATESPACE}:openshell-driver
current=$(kubectl-ate get access-policy -a "$ATESPACE" -o json 2>/dev/null)  # exits 0 with a sentence when there is none
if [ "${current:0:1}" = "{" ]; then
  printf '%s' "$current" > "$DIR/access-policy.current.json"
  # An update replaces the policy and needs its uid and version; keep what is there.
  python3 "$REPO/harness/scripts/access-policy-add-editor.py" "$DIR/access-policy.current.json" "$MEMBER" > "$DIR/access-policy.json"
  kubectl-ate update access-policy -a "$ATESPACE" -f "$DIR/access-policy.json" >/dev/null
else
  render "$REPO/harness/gateway/access-policy.yaml.tmpl" > "$DIR/access-policy.yaml"
  kubectl-ate create access-policy -a "$ATESPACE" -f "$DIR/access-policy.yaml" >/dev/null
fi

step "configuration and pod"
# The configuration last, with the restart: conformance.sh reads it as what
# the driver runs with.
render "$REPO/harness/gateway/gateway.toml.tmpl" > "$DIR/gateway.toml"
render "$REPO/harness/gateway/driver.toml.tmpl" > "$DIR/driver.toml"
kubectl -n "$ATESPACE" create configmap openshell-gateway-config --from-file=gateway.toml="$DIR/gateway.toml" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
kubectl -n "$ATESPACE" create configmap openshell-driver-config --from-file=driver.toml="$DIR/driver.toml" --dry-run=client -o yaml | kubectl apply -f - >/dev/null
render "$REPO/harness/gateway/supervisor.yaml.tmpl" | kubectl apply -f - >/dev/null
render "$REPO/harness/gateway/deployment.yaml.tmpl" | kubectl apply -f - >/dev/null
# Before the restart: the new gateway's token is a newer version of the Secret.
token_version() { kubectl -n openshell-supervisor get secret openshell-supervisor-token -o jsonpath='{.metadata.resourceVersion}'; }
before=$(token_version)
kubectl -n "$ATESPACE" rollout restart deploy/openshell-gateway >/dev/null
kubectl -n "$ATESPACE" rollout status deploy/openshell-gateway --timeout=300s >/dev/null ||
  { kubectl -n "$ATESPACE" logs deploy/openshell-gateway --tail=40 || true; fail "the gateway pod did not come up"; }
kubectl -n openshell-supervisor rollout status deploy/openshell-supervisor --timeout=300s >/dev/null ||
  { kubectl -n openshell-supervisor logs -l app=openshell-supervisor --prefix --tail=40 || true; fail "the supervisor pods did not come up"; }
# A supervisor pod is ready with no token and with no gateway. The old gateway
# pod is gone before the new one starts, so an acceptance after that start is
# the new gateway's. Each supervisor pod that is not stopping must have one.
since=$(kubectl -n "$ATESPACE" get pod -l app=openshell-gateway -o jsonpath='{.items[*].status.containerStatuses[0].state.running.startedAt}')
[[ $since =~ ^[^[:space:]]+$ ]] || fail "expected one running gateway pod, got the start times: $since"
attached() {
  local version pods pod log
  version=$(token_version) || return 1
  [ "$version" != "$before" ] || return 1
  pods=$(kubectl -n openshell-supervisor get pod -l app=openshell-supervisor \
    -o go-template='{{range .items}}{{if not .metadata.deletionTimestamp}}{{.metadata.name}}{{"\n"}}{{end}}{{end}}') || return 1
  [ -n "$pods" ] || return 1
  for pod in $pods; do
    log=$(kubectl -n openshell-supervisor logs "$pod" --since-time="$since" 2>/dev/null) || return 1
    grep -q 'gateway accepted the supervisor host' <<<"$log" || return 1
  done
}
for ((i = 0; i < 90; i++)); do attached && break; sleep 2; done
attached || {
  kubectl -n "$ATESPACE" logs deploy/openshell-gateway --tail=40 || true
  kubectl -n openshell-supervisor logs -l app=openshell-supervisor --prefix --tail=40 || true
  fail "the gateway wrote no supervisor token, or a supervisor did not attach to it"
}
echo "gateway https://$GATEWAY_HOST:$GATEWAY_PORT, endpoint of the agents https://$LAUNCH_HOST:$LAUNCH_PORT"
echo "CLI: kubectl -n $ATESPACE port-forward svc/openshell-gateway $GATEWAY_PORT:$GATEWAY_PORT, then"
echo "     openshell --gateway-endpoint https://127.0.0.1:$GATEWAY_PORT --gateway-insecure sandbox list"

# The front asks the driver at its start, so it comes after the gateway. The
# name is the one in the certificate of the endpoint of the agents.
export DRIVER_FRONT_API=$LAUNCH_HOST:$FRONT_API_PORT
"$REPO/harness/scripts/front-up.sh"
