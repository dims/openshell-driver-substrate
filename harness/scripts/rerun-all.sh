#!/usr/bin/env bash
# The whole run from a clean host: tear down what an earlier run left, then
# kind-up.sh, examples/helpdesk/build.sh, gateway-up.sh, gateway-test.sh,
# soak.sh and exit-test.sh. With WITH_MODEL=1, model-up.sh and
# gateway-test.sh with the model follow. Each step writes its own log under
# $WORK/logs and must leave its evidence line there; the run stops at the
# first step that does not. The last line printed is RERUN_PASS or
# RERUN_FAIL <step>, and $WORK/rerun.result holds the same line.
#
#   harness/scripts/rerun-all.sh [soak runs, default 10]
#
# The teardown deletes the kind cluster and its registry, WORK and out/.
# Environment: what the step scripts take, with WORK (default
# $HOME/openshell-substrate) and REGISTRY (default localhost:5001).
set -u -o pipefail
REPO=$(cd "$(dirname "$0")/../.." && pwd)
export WORK=${WORK:-$HOME/openshell-substrate}
export REGISTRY=${REGISTRY:-localhost:5001}
SOAK_RUNS=${1:-10}
LOGS=$WORK/logs
# The first lifecycle run and the soak run before the model exists.
model=${WITH_MODEL:-}
unset WITH_MODEL
current=teardown

step() { printf '\n== %s %s\n' "$(date -u +%H:%M:%SZ)" "$*"; }
finish() {
  local rc=$? line=RERUN_PASS
  [ "$rc" -eq 0 ] || line="RERUN_FAIL $current"
  mkdir -p "$WORK"
  echo "$line" | tee "$WORK/rerun.result"
}
trap finish EXIT
run() {  # name evidence command...
  current=$1; local evidence=$2 log=$LOGS/$1.log; shift 2
  step "$current"
  "$@" > "$log" 2>&1 || { tail -40 "$log"; exit 1; }
  grep -q -E -- "$evidence" "$log" || { tail -40 "$log"; echo "no '$evidence' in $log" >&2; exit 1; }
  tail -3 "$log"
}

step "teardown"
case $WORK in ''|/|"$HOME") echo "refusing to remove WORK='$WORK'" >&2; exit 1 ;; esac
kind delete cluster >/dev/null 2>&1
docker rm -f -v kind-registry >/dev/null 2>&1
rm -rf "$WORK" "$REPO/out"
mkdir -p "$LOGS"
left=$(docker ps -a --format '{{.Names}}' | grep -c -E '^kind')
[ "$left" -eq 0 ] || { echo "$left kind containers are left" >&2; exit 1; }
echo "driver $(git -C "$REPO" rev-parse HEAD 2>/dev/null || echo 'not a git checkout')"

run kind-up '^== .* done$' "$REPO/harness/scripts/kind-up.sh"
run helpdesk-build '^SANDBOX_IMAGE=.*@sha256:[0-9a-f]{64}$' "$REPO/examples/helpdesk/build.sh"
run gateway-up '^gateway https://' "$REPO/harness/scripts/gateway-up.sh"
run gateway-test '^GATEWAY_TEST_EXIT=0$' "$REPO/harness/scripts/gateway-test.sh"
run soak "^SOAK_PASS $SOAK_RUNS of $SOAK_RUNS;" "$REPO/harness/scripts/soak.sh" "$SOAK_RUNS"
run exit-test '^EXIT_TEST_EXIT=0$' "$REPO/harness/scripts/exit-test.sh"
if [ -n "$model" ]; then
  run model-up ' serves ' "$REPO/examples/helpdesk/model-up.sh"
  run gateway-test-model '^GATEWAY_TEST_EXIT=0$' env WITH_MODEL=1 "$REPO/harness/scripts/gateway-test.sh"
  # Only a run with the model prints this line.
  grep -q '^GATEWAY_TEST_MODEL ' "$LOGS/gateway-test-model.log" ||
    { echo "no '^GATEWAY_TEST_MODEL ' in $LOGS/gateway-test-model.log" >&2; exit 1; }
fi
