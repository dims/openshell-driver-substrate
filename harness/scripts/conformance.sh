#!/usr/bin/env bash
# OpenShell's conformance program against the harness gateway: builds
# openshell-conformance at the commit the gateway runs, opens the port-forward,
# registers the gateway in a CLI config directory of its own with
# client-config.sh, waits for the gateway, then runs the suite. Needs the Ubuntu image of
# harness/conformance/build.sh, built before gateway-up.sh so that it is the
# gateway's default image. Many tests start a server on this host, which a
# sandbox reaches as host.openshell.internal: the script checks first that a
# pod of the cluster reaches one. The last line
# printed is CONFORMANCE_EXIT=<rc>: 0 every test passed, 1 a test failed,
# 2 tests could not run.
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
rc=2 PF='' LISTENER=''

step() { printf '\n== %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
fail() { echo "FAILED: $*" >&2; exit 2; }
finish() {
  [ -z "$PF" ] || kill "$PF" 2>/dev/null
  [ -z "$LISTENER" ] || kill "$LISTENER" 2>/dev/null
  echo "CONFORMANCE_EXIT=$rc"
  exit "$rc"
}
trap finish EXIT

OPENSHELL_TEST_UNSUPPORTED=$(grep -v '^#' "$REPO/harness/conformance/unsupported.txt" | paste -sd, -)
export OPENSHELL_TEST_UNSUPPORTED

step "tools"
for t in cargo git kubectl openssl python3 ssh ssh-keygen openshell; do command -v "$t" >/dev/null || fail "$t is not on PATH"; done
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
grep -q '^host_gateway_ip = ' <<<"$driver_toml" || fail "the driver has no host_gateway_ip: run gateway-up.sh"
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
python3 "$REPO/harness/scripts/listen-once.py" "$OUT/host-probe.port" &
LISTENER=$!
for _ in $(seq 50); do [ -s "$OUT/host-probe.port" ] && break; sleep 0.1; done
[ -s "$OUT/host-probe.port" ] || fail "listen-once.py wrote no port"
kubectl -n "$ATESPACE" exec deploy/openshell-gateway -c driver -- \
  timeout 10 bash -c "exec 3<>/dev/tcp/host.openshell.internal/$(cat "$OUT/host-probe.port")" > "$OUT/host-probe.log" 2>&1 || {
  cat "$OUT/host-probe.log" >&2
  fail "a pod does not reach this host as host.openshell.internal: see the host firewall notes of the README"
}
LISTENER=''
echo "a pod reaches this host"

step "ready"
"$CONF" list > "$OUT/list.txt" || fail "openshell-conformance list"
"$CONF" ready --timeout 120 > "$OUT/ready.log" 2>&1 || { tail -20 "$OUT/ready.log"; fail "the gateway is not ready for the test kit"; }
tail -2 "$OUT/ready.log"

step "run $*"
"$CONF" run "$@" --junit "$OUT/junit.xml" 2>&1 | tee "$OUT/run.log"
rc=${PIPESTATUS[0]}
echo "report: $OUT/junit.xml"
[ "$OPENSHELL_SUITE_REF" = "$OPENSHELL_VERSION" ] || echo "suite: $OPENSHELL_SUITE_REF, gateway and CLI: $OPENSHELL_VERSION"
