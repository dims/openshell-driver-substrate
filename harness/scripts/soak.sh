#!/usr/bin/env bash
# Run gateway-test.sh N times in a row and stop at the first failure.
#
#   harness/scripts/soak.sh 10
#
# Each run's output goes to SOAK_LOGS (default $WORK/logs/soak-<utc time>, with
# WORK as in kind-up.sh).
set -o nounset -o pipefail
N=${1:-10}
[[ $N =~ ^[1-9][0-9]{0,8}$ ]] || { echo "soak.sh: the count must be from 1 to 999999999, not '$N'" >&2; exit 2; }
HERE=$(cd "$(dirname "$0")" && pwd)
LOGS=${SOAK_LOGS:-${WORK:-$HOME/openshell-substrate}/logs/soak-$(date -u +%Y%m%dT%H%M%SZ)}
mkdir -p "$LOGS"
for ((i = 1; i <= N; i++)); do
  start=$(date +%s)
  if "$HERE/gateway-test.sh" > "$LOGS/run-$i.log" 2>&1; then
    echo "$(date -u +%H:%M:%SZ) run $i: pass in $(( $(date +%s) - start )) s"
  else
    echo "$(date -u +%H:%M:%SZ) run $i: FAIL after $(( $(date +%s) - start )) s; see $LOGS/run-$i.log"
    tail -15 "$LOGS/run-$i.log"
    exit 1
  fi
done
echo "SOAK_PASS $N of $N; logs in $LOGS"
