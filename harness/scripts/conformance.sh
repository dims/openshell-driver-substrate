#!/usr/bin/env bash
# OpenShell's conformance program against the harness gateway: builds
# openshell-conformance at the commit the gateway runs, opens the port-forward,
# registers the gateway in a CLI config directory of its own with
# client-config.sh, waits for the gateway, then runs the suite. Needs the Ubuntu image of
# harness/conformance/build.sh, built before gateway-up.sh so that it is the
# gateway's default image. Many tests start a server on this host, which a
# sandbox reaches as host.openshell.internal: a member of the supervisor pool
# dials it. For the time of the run the script lets the members dial this
# host (harness/conformance/host-servers.yaml.tmpl), and it checks first that
# a sandbox reaches a server here. The last line
# printed is CONFORMANCE_EXIT=<rc>: 0 every test passed, 1 a test failed,
# 2 tests could not run, or the script could not show that what it made in
# the cluster and in the gateway is gone.
#
#   harness/scripts/conformance.sh [FILTER]...
#
# A filter selects the tests whose name contains it. With no filter, the whole
# suite. The tests of harness/conformance/unsupported.txt are reported as
# skipped; an entry there that names no test stops the run with exit 2.
# The report is $WORK/logs/conformance/<UTC time>/junit.xml, beside run.log
# and list.txt.
# Environment: WORK (default $HOME/openshell-substrate), ATESPACE (default
# ate-openshell-microvm), OPENSHELL_VERSION (a commit; default the one
# Cargo.toml pins), OPENSHELL_SUITE_REF (the commit of the suite to build and
# run against that gateway and CLI, for example the head of a pull request;
# default OPENSHELL_VERSION), GATEWAY_LOCAL_PORT (default 17670),
# OPENSHELL_TEST_BASE_IMAGE and OPENSHELL_TEST_PYTHON_IMAGE (by digest;
# default the image of out/conformance.env).
set -u -o pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
WORK=${WORK:-$HOME/openshell-substrate}
export ATESPACE=${ATESPACE:-ate-openshell-microvm}
# shellcheck source=harness/scripts/pins.sh
. "$REPO/harness/scripts/pins.sh"
OPENSHELL_VERSION=${OPENSHELL_VERSION:-$OPENSHELL_REV}
OPENSHELL_SUITE_REF=${OPENSHELL_SUITE_REF:-$OPENSHELL_VERSION}
GW_PORT=${GATEWAY_LOCAL_PORT:-17670}
NAME=substrate-kind
PKI=$WORK/gateway/pki
SRC=$WORK/openshell
OUT=$WORK/logs/conformance/$(date -u +%Y%m%dT%H%M%SZ)
export PATH=$WORK/bin:$PATH
rc=2 PF='' LISTENER='' HOST_POLICY='' PROBE=''

step() { printf '\n== %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
fail() { echo "FAILED: $*" >&2; exit 2; }
probe_state() {  # stdout: absent or owned, for the probe sandbox of this run in the gateway
  local list
  list=$(openshell sandbox list --selector "openshell-conformance-run=$CONFORMANCE_RUN" -o json 2>/dev/null) || return 1
  # One whole page: no sandbox, or the probe with the label of this run. Each other answer is none.
  jq -ser --arg probe "$PROBE" --arg run "$CONFORMANCE_RUN" '
    if length != 1 or .[0].next_page_token != "" then error("not one whole page")
    else .[0].sandboxes |
      if . == [] then "absent"
      elif type == "array" and length == 1 and .[0].name == $probe and .[0].labels["openshell-conformance-run"] == $run
      then "owned"
      else error("not the probe of this run")
      end
    end' <<<"$list" 2>/dev/null
}
remove_probe() {  # the probe sandbox of this run leaves the gateway
  local i state
  # The label shows that a sandbox is of this run, and the name does not. The
  # delete is by name, after the check.
  state=$(probe_state) || return 1
  case $state in
    absent) return 0 ;;
    owned) ;;
    *) return 1 ;;
  esac
  openshell sandbox delete "$PROBE" >/dev/null 2>&1
  for ((i = 0; i < 30; i++)); do
    state=$(probe_state) && [ "$state" = absent ] && return 0
    sleep 2
  done
  return 1
}
finish() {
  local left
  if [ -n "$HOST_POLICY" ]; then
    kubectl -n openshell-supervisor delete networkpolicy -l "openshell-conformance-run=$CONFORMANCE_RUN" \
      --field-selector metadata.name=supervisor-to-test-host >/dev/null
    left=$(kubectl -n openshell-supervisor get networkpolicy supervisor-to-test-host --ignore-not-found -o name) && [ -z "$left" ] ||
      { echo "FAILED: no proof that the network policy supervisor-to-test-host is gone after the run: delete it when no other run uses it" >&2; rc=2; }
  fi
  # The delete needs the port-forward.
  if [ -n "$PROBE" ]; then
    remove_probe ||
      { echo "FAILED: no proof that the sandbox $PROBE of this run is gone: delete the one with the label openshell-conformance-run=$CONFORMANCE_RUN" >&2; rc=2; }
  fi
  # The next run finds the two ports free.
  [ -z "$LISTENER" ] || { kill "$LISTENER" 2>/dev/null; wait "$LISTENER" 2>/dev/null; }
  [ -z "$PF" ] || { kill "$PF" 2>/dev/null; wait "$PF" 2>/dev/null; }
  echo "CONFORMANCE_EXIT=$rc"
  exit "$rc"
}
trap finish EXIT

OPENSHELL_TEST_UNSUPPORTED=$(grep -v '^#' "$REPO/harness/conformance/unsupported.txt" | paste -sd, -)
export OPENSHELL_TEST_UNSUPPORTED

step "tools"
for t in cargo git jq kubectl openssl python3 ssh ssh-keygen openshell; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
[[ $OPENSHELL_VERSION =~ ^[0-9a-f]{40}$ ]] || fail "OPENSHELL_VERSION must be a commit, and it is $OPENSHELL_VERSION"
[[ $OPENSHELL_SUITE_REF =~ ^[0-9a-f]{40}$ ]] || fail "OPENSHELL_SUITE_REF must be a commit, and it is $OPENSHELL_SUITE_REF"
# The suite tests the CLI of the gateway's commit.
built_at "$(openshell --version)" "$OPENSHELL_VERSION" "$SRC" ||
  fail "the openshell CLI on PATH is not $OPENSHELL_VERSION: run gateway-up.sh with that OPENSHELL_VERSION"
[ -f "$PKI/ca.key" ] || fail "no $PKI/ca.key: run gateway-up.sh"
[ -f "$REPO/out/conformance.env" ] || fail "no out/conformance.env: run harness/conformance/build.sh, then gateway-up.sh"
# shellcheck source=/dev/null  # CONFORMANCE_IMAGE
. "$REPO/out/conformance.env"
TEST_IMAGE=$CONFORMANCE_IMAGE
driver_toml=$(kubectl -n "$ATESPACE" get configmap openshell-driver-config -o jsonpath='{.data.driver\.toml}')
grep -qxF "default = \"$TEST_IMAGE\"" <<<"$driver_toml" ||
  fail "the gateway's default image is not $TEST_IMAGE: run gateway-up.sh after harness/conformance/build.sh"
HOST_GATEWAY_IP=$(sed -n 's/^host_gateway_ip = "\(.*\)"$/\1/p' <<<"$driver_toml")
[[ $HOST_GATEWAY_IP =~ ^[0-9]+(\.[0-9]+){3}$ ]] || fail "the driver's host_gateway_ip is no IPv4 address: run gateway-up.sh"
# What this run makes in the cluster, in the gateway and on this host carries
# the id, and the run deletes only what carries it.
CONFORMANCE_RUN=$(openssl rand -hex 16) || fail "openssl made no id for the run"
export HOST_GATEWAY_IP CONFORMANCE_RUN
mkdir -p "$OUT"

step "openshell-conformance at $OPENSHELL_SUITE_REF"
[ -d "$SRC/.git" ] || git clone -q https://github.com/ai-openshell/openshell.git "$SRC" || fail "the clone of OpenShell"
# By its hash: the head of a pull request is on no branch of the origin.
git -C "$SRC" cat-file -e "$OPENSHELL_SUITE_REF^{commit}" 2>/dev/null || git -C "$SRC" fetch -q origin "$OPENSHELL_SUITE_REF"
git -C "$SRC" checkout -q --detach "$OPENSHELL_SUITE_REF" || fail "no commit $OPENSHELL_SUITE_REF in $SRC"
CONF=$SRC/tests/suites/conformance/target/debug/openshell-conformance
# A build for a target that the environment names writes to another place.
rm -f "$CONF"
cargo build -q --locked --manifest-path "$SRC/tests/suites/conformance/Cargo.toml" --target-dir "$SRC/tests/suites/conformance/target" \
  --bin openshell-conformance > "$OUT/build.log" 2>&1 || { tail -20 "$OUT/build.log"; fail "the build of openshell-conformance"; }
[ -x "$CONF" ] || fail "the build wrote no $CONF"

step "port-forward"
kubectl -n "$ATESPACE" port-forward svc/openshell-gateway "$GW_PORT:17670" > "$OUT/port-forward.log" 2>&1 &
PF=$!

step "gateway registration"
# The test kit and the CLI find a gateway by its registered name. A client
# variable of the calling shell would answer in its place.
unset OPENSHELL_GATEWAY_ENDPOINT OPENSHELL_GATEWAY_INSECURE
export XDG_CONFIG_HOME=$WORK/conformance-config
WORK=$WORK GATEWAY_LOCAL_PORT=$GW_PORT GATEWAY_NAME=$NAME \
  "$REPO/harness/scripts/client-config.sh" "$XDG_CONFIG_HOME" || fail "the gateway registration"
export OPENSHELL_GATEWAY=$NAME
OPENSHELL_BIN=$(command -v openshell)
export OPENSHELL_BIN
export OPENSHELL_TEST_BASE_IMAGE=${OPENSHELL_TEST_BASE_IMAGE:-$TEST_IMAGE}
export OPENSHELL_TEST_PYTHON_IMAGE=${OPENSHELL_TEST_PYTHON_IMAGE:-$TEST_IMAGE}
echo "test images: base $OPENSHELL_TEST_BASE_IMAGE, python $OPENSHELL_TEST_PYTHON_IMAGE"

step "host.openshell.internal"
render() { "$REPO/harness/scripts/render.sh" "$REPO/harness/conformance/$1"; }
HOST_POLICY=1
# Not apply: a policy of the name that is there is not of this run.
render host-servers.yaml.tmpl | kubectl create -f - >/dev/null || fail "no network policy for the servers of this host"
python3 "$REPO/harness/scripts/listen-once.py" "$OUT/host-probe.port" "$CONFORMANCE_RUN" &
LISTENER=$!
for _ in $(seq 50); do [ -s "$OUT/host-probe.port" ] && break; sleep 0.1; done
[ -s "$OUT/host-probe.port" ] || fail "listen-once.py wrote no port"
HOST_PROBE_PORT=$(cat "$OUT/host-probe.port")
export HOST_PROBE_PORT
render host-probe.yaml.tmpl > "$OUT/host-probe.yaml" || fail "no policy for the sandbox of the host probe"
# The gateway takes a name of 19 characters.
PROBE=probe-${CONFORMANCE_RUN:0:8}
openshell sandbox create --name "$PROBE" --label "openshell-conformance-run=$CONFORMANCE_RUN" --from "$TEST_IMAGE" \
  --policy "$OUT/host-probe.yaml" --detach -- sleep infinity > "$OUT/host-probe.log" 2>&1 ||
  { cat "$OUT/host-probe.log" >&2; fail "the create of the host probe sandbox"; }
phase=''
for ((i = 0; i < 90; i++)); do
  phase=$(openshell sandbox get "$PROBE" -o json 2>/dev/null | jq -r '.phase // empty')
  [ "$phase" != Ready ] || break
  sleep 2
done
[ "$phase" = Ready ] || fail "the host probe sandbox is '$phase', not Ready"
# The answer of listen-once.py for this run, not one of another server on the port.
probe='import sys, urllib.request; answer = urllib.request.urlopen(sys.argv[1] + sys.argv[2], timeout=20)'
probe+='; sys.exit(None if answer.status == 204 and answer.headers["X-Probe"] == sys.argv[2] else "the answer is not of listen-once.py")'
openshell sandbox exec "$PROBE" -- python3 -c "$probe" \
  "http://host.openshell.internal:$HOST_PROBE_PORT/" "$CONFORMANCE_RUN" >> "$OUT/host-probe.log" 2>&1 || {
  cat "$OUT/host-probe.log" >&2
  fail "a sandbox does not reach this host as host.openshell.internal: see the host firewall notes of the README"
}
wait "$LISTENER" || fail "listen-once.py got no request of the host probe sandbox"
LISTENER=''
remove_probe || fail "the host probe sandbox did not leave the gateway"
PROBE=''
echo "a sandbox reaches this host"

step "ready"
"$CONF" list > "$OUT/list.txt" || fail "openshell-conformance list"
"$CONF" ready --timeout 120 > "$OUT/ready.log" 2>&1 || { tail -20 "$OUT/ready.log"; fail "the gateway is not ready for the test kit"; }
tail -2 "$OUT/ready.log"

step "run $*"
"$CONF" run "$@" --junit "$OUT/junit.xml" 2>&1 | tee "$OUT/run.log"
rc=${PIPESTATUS[0]}
echo "report: $OUT/junit.xml"
[ "$OPENSHELL_SUITE_REF" = "$OPENSHELL_VERSION" ] || echo "suite: $OPENSHELL_SUITE_REF, gateway and CLI: $OPENSHELL_VERSION"
